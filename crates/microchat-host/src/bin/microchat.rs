use microchat_api::{
    decode_ui_action, encode_ui_snapshot, UiActionKind, UiTranscriptEntry, CAP_UI_SHELL,
    METHOD_UI_TICK, STATUS_CANCELLED,
};
use microchat_host::shell::{
    active_ui_plugin, command_usage, completion_eligible, completion_matches, consent_card_lines,
    startup_lines, ShellSession,
};
use microchat_host::{FsEvent, Manager, ManagerConfig, PluginFileView};
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CONSENT_PROMPT: &str = "Accept [y] / Deny [n] / later [Enter]: ";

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
         When an enabled ui.shell plugin is active in an interactive terminal,\n\
         microchat opens it instead of the plain prompt.\n\
         The host kernel owns plugin consent/management and routing.\n\
         Chat and other user features are plugins."
    );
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
    for line in consent_card_lines(file) {
        println!("{line}");
    }
}

fn print_entries(entries: &[UiTranscriptEntry]) {
    for entry in entries {
        println!("{}", entry.text);
    }
}

fn render_pipe_prompt(consent_active: bool) {
    if consent_active {
        print!("{CONSENT_PROMPT}");
    } else {
        print!("> ");
    }
    let _ = io::stdout().flush();
}

fn card_key(shell: &ShellSession) -> Option<String> {
    shell.consent_card_key().map(str::to_string)
}

fn print_new_consent_card(shell: &ShellSession, before: Option<String>, after: Option<String>) {
    if before != after {
        if let Some(card) = shell.current_consent() {
            print_consent_card(card);
        }
    }
}

fn interactive_stdin() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

fn interactive_tui_terminal() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliOutcome {
    Finished,
    UiAvailable,
}

fn handle_cli_fs_event(
    shell: &mut ShellSession,
    editor: &mut LineEditor,
    event: FsEvent,
) {
    let before = card_key(shell);
    let response = shell.handle_fs(event);
    let after = card_key(shell);
    if !response.messages.is_empty() || before != after {
        editor.clear_block();
        print_entries(&response.messages);
        if before != after {
            if let Some(card) = shell.current_consent() {
                print_consent_card(card);
                editor.reset_for_prompt_change();
            }
        }
        editor.redraw(shell.current_consent().is_some());
    }
}

fn run_interactive_cli(
    manager: &Arc<Manager>,
    shell: &mut ShellSession,
    allow_tui: bool,
    printed_startup: &mut bool,
    _guard: TerminalGuard,
) -> CliOutcome {
    let mut editor = LineEditor::new();
    if !*printed_startup {
        for line in startup_lines(manager) {
            println!("{line}");
        }
        *printed_startup = true;
    }
    if let Some(card) = shell.current_consent() {
        print_consent_card(card);
    }

    let (fs_tx, fs_rx) = mpsc::channel::<FsEvent>();
    let _watcher = match manager.watch(Duration::from_millis(500), move |event| {
        let _ = fs_tx.send(event);
    }) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            eprintln!("failed to start plugin watcher: {error}");
            None
        }
    };

    editor.redraw(shell.current_consent().is_some());
    let mut pending = VecDeque::new();
    let mut outcome = CliOutcome::Finished;

    'main: loop {
        loop {
            match fs_rx.try_recv() {
                Ok(event) => handle_cli_fs_event(shell, &mut editor, event),
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if allow_tui && active_ui_plugin(manager).is_some() {
            editor.clear_block();
            outcome = CliOutcome::UiAvailable;
            break 'main;
        }
        if !input_ready(&pending, 40) {
            continue;
        }
        let Some(key) = next_tty_key(&mut pending) else {
            editor.clear_block();
            break 'main;
        };
        let consent_active = shell.current_consent().is_some();
        if editor.confirm_exit {
            match key {
                Key::CtrlC | Key::CtrlD => {
                    editor.clear_block();
                    break 'main;
                }
                Key::Escape => {
                    editor.confirm_exit = false;
                    editor.redraw(consent_active);
                }
                _ => {}
            }
            continue;
        }
        match key {
            Key::CtrlC | Key::CtrlD => {
                editor.completion_open = false;
                editor.confirm_exit = true;
                editor.redraw(consent_active);
            }
            Key::Escape => {
                if editor.completion_open {
                    editor.completion_open = false;
                } else {
                    editor.buffer.clear();
                }
                editor.redraw(consent_active);
            }
            Key::Tab => {
                if !consent_active && completion_eligible(&editor.buffer) {
                    if editor.completion_open {
                        let matches = completion_matches(&editor.buffer);
                        if matches.len() == 1 {
                            editor.buffer = matches[0].name.to_string();
                            editor.completion_open = false;
                        }
                    } else {
                        editor.completion_open = true;
                    }
                    editor.redraw(false);
                }
            }
            Key::Enter => {
                let line = editor.take_buffer();
                editor.clear_block();
                let before = card_key(shell);
                let response = shell.submit_line(&line);
                print_entries(&response.messages);
                if response.exit {
                    break 'main;
                }
                let after = card_key(shell);
                if before != after {
                    if let Some(card) = shell.current_consent() {
                        print_consent_card(card);
                        editor.reset_for_prompt_change();
                    }
                }
                editor.redraw(shell.current_consent().is_some());
            }
            Key::Backspace => {
                if !editor.buffer.is_empty() {
                    editor.buffer.pop();
                    if editor.completion_open && !completion_eligible(&editor.buffer) {
                        editor.completion_open = false;
                    }
                    editor.redraw(consent_active);
                }
            }
            Key::Char(ch) => {
                editor.buffer.push(ch);
                if editor.completion_open && !completion_eligible(&editor.buffer) {
                    editor.completion_open = false;
                }
                editor.redraw(consent_active);
            }
        }
        if allow_tui && active_ui_plugin(manager).is_some() {
            editor.clear_block();
            outcome = CliOutcome::UiAvailable;
            break 'main;
        }
    }

    if outcome == CliOutcome::Finished {
        println!();
    }
    outcome
}

fn run_pipe_cli(
    manager: &Arc<Manager>,
    shell: &mut ShellSession,
    printed_startup: &mut bool,
) -> CliOutcome {
    if !*printed_startup {
        for line in startup_lines(manager) {
            println!("{line}");
        }
        *printed_startup = true;
    }
    if let Some(card) = shell.current_consent() {
        print_consent_card(card);
    }
    render_pipe_prompt(shell.current_consent().is_some());

    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
    let input_tx = ui_tx.clone();
    thread::spawn(move || line_input_loop(input_tx));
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

    loop {
        match ui_rx.recv() {
            Ok(UiEvent::Line(None)) => break,
            Ok(UiEvent::Fs(event)) => {
                let before = card_key(shell);
                let response = shell.handle_fs(event);
                let after = card_key(shell);
                if !response.messages.is_empty() || before != after {
                    println!();
                    print_entries(&response.messages);
                    print_new_consent_card(shell, before, after);
                    render_pipe_prompt(shell.current_consent().is_some());
                }
            }
            Ok(UiEvent::Line(Some(line))) => {
                let before = card_key(shell);
                let response = shell.submit_line(&line);
                print_entries(&response.messages);
                if response.exit {
                    break;
                }
                let after = card_key(shell);
                print_new_consent_card(shell, before, after);
                render_pipe_prompt(shell.current_consent().is_some());
            }
            Err(_) => break,
        }
    }
    CliOutcome::Finished
}

fn run_cli_loop(
    manager: &Arc<Manager>,
    shell: &mut ShellSession,
    allow_tui: bool,
    printed_startup: &mut bool,
) -> CliOutcome {
    if interactive_stdin() {
        match TerminalGuard::enter() {
            Ok(guard) => {
                return run_interactive_cli(manager, shell, allow_tui, printed_startup, guard);
            }
            Err(error) => eprintln!("warning: interactive terminal setup failed: {error}"),
        }
    }
    run_pipe_cli(manager, shell, printed_startup)
}

struct TuiOutcome {
    kind: TuiOutcomeKind,
    displayed: bool,
}

enum TuiOutcomeKind {
    Quit,
    Unavailable(String),
    Error(String),
}

fn run_tui_loop(manager: &Arc<Manager>, shell: &mut ShellSession, identity: &str) -> TuiOutcome {
    let (fs_tx, fs_rx) = mpsc::channel::<FsEvent>();
    let _watcher = match manager.watch(Duration::from_millis(500), move |event| {
        let _ = fs_tx.send(event);
    }) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            eprintln!("failed to start plugin watcher: {error}");
            None
        }
    };
    let mut displayed = false;

    loop {
        loop {
            match fs_rx.try_recv() {
                Ok(event) => {
                    let _ = shell.handle_fs(event);
                }
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }

        let snapshot = shell.ui_snapshot();
        let payload = encode_ui_snapshot(&snapshot);
        match manager.invoke_identity(identity, CAP_UI_SHELL, METHOD_UI_TICK, &payload) {
            Ok(bytes) => {
                let action = match decode_ui_action(&bytes) {
                    Ok(action) => action,
                    Err(error) => {
                        return TuiOutcome {
                            kind: TuiOutcomeKind::Error(format!(
                                "TUI plugin {identity} returned an invalid response: {error}"
                            )),
                            displayed,
                        };
                    }
                };
                displayed = true;
                match action.kind {
                    UiActionKind::Tick => {}
                    UiActionKind::Submit => {
                        let response = shell.submit_line(&action.text);
                        if response.exit {
                            return TuiOutcome {
                                kind: TuiOutcomeKind::Quit,
                                displayed,
                            };
                        }
                    }
                    UiActionKind::Quit => {
                        return TuiOutcome {
                            kind: TuiOutcomeKind::Quit,
                            displayed,
                        };
                    }
                }
            }
            Err(microchat_host::ManagerError::UnknownPlugin(_)) => {
                return TuiOutcome {
                    kind: TuiOutcomeKind::Unavailable(format!(
                        "TUI plugin {identity} is no longer active; returning to plain prompt."
                    )),
                    displayed,
                };
            }
            Err(microchat_host::ManagerError::Invoke(error)) => {
                if error.status == STATUS_CANCELLED {
                    return TuiOutcome {
                        kind: TuiOutcomeKind::Unavailable(format!(
                            "TUI plugin {identity} stopped accepting work; returning to plain prompt."
                        )),
                        displayed,
                    };
                }
                return TuiOutcome {
                    kind: TuiOutcomeKind::Error(format!("TUI plugin {identity} failed: {error}")),
                    displayed,
                };
            }
            Err(error) => {
                return TuiOutcome {
                    kind: TuiOutcomeKind::Error(format!(
                        "TUI plugin {identity} invocation failed: {error}"
                    )),
                    displayed,
                };
            }
        }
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

    let mut shell = ShellSession::new(manager.clone());
    let mut printed_startup = false;
    let mut allow_tui = true;

    loop {
        let ui_plugin = if allow_tui && interactive_tui_terminal() {
            active_ui_plugin(&manager)
        } else {
            None
        };
        if let Some(identity) = ui_plugin {
            let outcome = run_tui_loop(&manager, &mut shell, &identity);
            if outcome.displayed {
                printed_startup = true;
            }
            match outcome.kind {
                TuiOutcomeKind::Quit => break,
                TuiOutcomeKind::Unavailable(message) => {
                    println!("{message}");
                    let next = active_ui_plugin(&manager);
                    if next.is_some() && next.as_deref() == Some(identity.as_str()) {
                        allow_tui = false;
                    }
                }
                TuiOutcomeKind::Error(message) => {
                    eprintln!("{message}");
                    allow_tui = false;
                }
            }
        } else {
            let cli_allow_tui = allow_tui && interactive_tui_terminal();
            let outcome = run_cli_loop(&manager, &mut shell, cli_allow_tui, &mut printed_startup);
            match outcome {
                CliOutcome::Finished => break,
                CliOutcome::UiAvailable => {
                    allow_tui = true;
                }
            }
        }
    }
}
