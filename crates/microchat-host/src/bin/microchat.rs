use microchat_api::{
    decode_ui_action, encode_ui_snapshot, UiActionKind, UiTranscriptEntry, CAP_UI_SHELL,
    METHOD_UI_TICK, STATUS_CANCELLED,
};
use microchat_host::shell::{
    active_ui_plugin, command_usage, completion_eligible, completion_matches, consent_card_lines,
    startup_lines, ShellSession,
};
use microchat_host::{FsEvent, Manager, ManagerConfig, PluginFileView};
use std::io::{self, BufRead, IsTerminal, Write};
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
    Up,
    Down,
    Enter,
    Escape,
    CtrlC,
    CtrlD,
}

enum UiEvent {
    Line(Option<String>),
    Fs(FsEvent),
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        #[cfg(windows)]
        let _ = crossterm::ansi_support::supports_ansi();
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn usage() {
    println!(
        "microchat - native AI harness host\n\
         \n\
         USAGE:\n\
         \x20 microchat [--plugins-dir DIR] [--data-dir DIR]\n\
         \x20 microchat --version\n\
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
    picker_selected: usize,
    picker_was_open: bool,
}

impl LineEditor {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            completion_open: false,
            confirm_exit: false,
            drawn_extra: 0,
            picker_selected: 0,
            picker_was_open: false,
        }
    }

    fn extra_lines(&self, modal_active: bool, picker_lines: &[String]) -> Vec<String> {
        if self.confirm_exit {
            return vec![
                "  Exit microchat? Press Ctrl-C or Ctrl-D again to exit, Esc to cancel.".to_string(),
            ];
        }
        if !picker_lines.is_empty() {
            return picker_lines.to_vec();
        }
        if modal_active || !self.completion_open {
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

    fn redraw(&mut self, prompt: &str, modal_active: bool, masked: bool, picker_lines: &[String]) {
        let shown: String = if masked {
            "*".repeat(self.buffer.chars().count())
        } else {
            self.buffer.clone()
        };
        let extras = self.extra_lines(modal_active, picker_lines);
        let mut out = String::from("\r");
        if self.drawn_extra > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn_extra));
        }
        out.push_str("\x1b[J");
        out.push_str(prompt);
        out.push_str(&shown);
        for line in &extras {
            out.push_str("\r\n");
            out.push_str(line);
        }
        let count = extras.len();
        if count > 0 {
            out.push_str(&format!("\x1b[{}A", count));
            out.push('\r');
            let column = display_width(prompt) + display_width(&shown);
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

fn print_lines_crlf(lines: &[String]) {
    let mut out = String::new();
    for line in lines {
        for part in line.split('\n') {
            out.push_str(part);
            out.push_str("\r\n");
        }
    }
    print!("{out}");
    let _ = io::stdout().flush();
}

fn print_consent_card_interactive(file: &PluginFileView) {
    print_lines_crlf(&consent_card_lines(file));
}

fn print_entries_interactive(entries: &[UiTranscriptEntry]) {
    let lines: Vec<String> = entries.iter().map(|entry| entry.text.clone()).collect();
    print_lines_crlf(&lines);
}

fn prompt_for(shell: &ShellSession) -> (String, bool, bool) {
    if let Some(prompt) = shell.secret_prompt() {
        (
            format!("{}: ", prompt.label),
            true,
            true,
        )
    } else if shell.current_consent().is_some() {
        (CONSENT_PROMPT.to_string(), true, false)
    } else {
        ("> ".to_string(), false, false)
    }
}

fn key_picker_lines(shell: &ShellSession, selected: usize) -> Vec<String> {
    if !shell.key_picker_open() {
        return Vec::new();
    }
    let keys = shell.provider_keys();
    let mut lines = vec![
        "  Select an API key (Up/Down then Enter, Esc to cancel):".to_string(),
    ];
    for (index, info) in keys.iter().enumerate() {
        let marker = if index == selected { "▶" } else { " " };
        let label = if info.display_name.is_empty() {
            info.key.clone()
        } else {
            format!("{} ({})", info.key, info.display_name)
        };
        let status = if info.configured { "set" } else { "missing" };
        lines.push(format!("  {marker} {label} — {status}"));
    }
    lines
}

fn redraw_prompt(editor: &mut LineEditor, shell: &ShellSession) {
    let picker_open = shell.key_picker_open();
    if picker_open != editor.picker_was_open {
        editor.picker_selected = 0;
        editor.picker_was_open = picker_open;
    }
    let len = shell.provider_keys().len();
    if len > 0 {
        editor.picker_selected = editor.picker_selected.min(len - 1);
    }
    let picker_lines = key_picker_lines(shell, editor.picker_selected);
    let (prompt, modal_active, masked) = prompt_for(shell);
    editor.redraw(&prompt, modal_active, masked, &picker_lines);
}

fn render_pipe_prompt(shell: &ShellSession) {
    let (prompt, _, _) = prompt_for(shell);
    print!("{prompt}");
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
    io::stdin().is_terminal()
}

fn interactive_tui_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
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
        print_entries_interactive(&response.messages);
        if before != after {
            if let Some(card) = shell.current_consent() {
                print_consent_card_interactive(card);
                editor.reset_for_prompt_change();
            }
        }
        editor.completion_open = false;
        redraw_prompt(editor, shell);
    }
}

fn submit_cli_line(shell: &mut ShellSession, editor: &mut LineEditor, line: &str) -> bool {
    editor.clear_block();
    let before = card_key(shell);
    let before_secret = shell.secret_prompt().map(|prompt| prompt.key.clone());
    let response = shell.submit_line(line);
    print_entries_interactive(&response.messages);
    if response.exit {
        return true;
    }
    let after = card_key(shell);
    let after_secret = shell.secret_prompt().map(|prompt| prompt.key.clone());
    if before != after {
        if let Some(card) = shell.current_consent() {
            print_consent_card_interactive(card);
            editor.reset_for_prompt_change();
        }
    }
    if before_secret != after_secret {
        editor.reset_for_prompt_change();
    }
    redraw_prompt(editor, shell);
    false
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
        print_lines_crlf(&startup_lines(manager));
        *printed_startup = true;
    }
    if let Some(card) = shell.current_consent() {
        print_consent_card_interactive(card);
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

    editor.completion_open = false;
    redraw_prompt(&mut editor, shell);
    let mut outcome = CliOutcome::Finished;

    'main: loop {
        let async_response = shell.pump_events();
        if !async_response.messages.is_empty() {
            editor.clear_block();
            print_entries_interactive(&async_response.messages);
            redraw_prompt(&mut editor, shell);
        }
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
        let ready = match crossterm::event::poll(Duration::from_millis(40)) {
            Ok(ready) => ready,
            Err(_) => {
                editor.clear_block();
                break 'main;
            }
        };
        if !ready {
            continue;
        }
        let key = match crossterm::event::read() {
            Ok(crossterm::event::Event::Key(event)) => {
                if event.kind == crossterm::event::KeyEventKind::Release {
                    continue;
                }
                match event.code {
                    crossterm::event::KeyCode::Char('c')
                        if event.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) =>
                    {
                        Key::CtrlC
                    }
                    crossterm::event::KeyCode::Char('d')
                        if event.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) =>
                    {
                        Key::CtrlD
                    }
                    crossterm::event::KeyCode::Esc => Key::Escape,
                    crossterm::event::KeyCode::Tab => Key::Tab,
                    crossterm::event::KeyCode::Up => Key::Up,
                    crossterm::event::KeyCode::Down => Key::Down,
                    crossterm::event::KeyCode::Enter => Key::Enter,
                    crossterm::event::KeyCode::Backspace => Key::Backspace,
                    crossterm::event::KeyCode::Char(ch) => Key::Char(ch),
                    _ => continue,
                }
            }
            Ok(_) => continue,
            Err(_) => {
                editor.clear_block();
                break 'main;
            }
        };
        let (_, modal_active, _) = prompt_for(shell);
        if editor.confirm_exit {
            match key {
                Key::CtrlC | Key::CtrlD => {
                    editor.clear_block();
                    break 'main;
                }
                Key::Escape => {
                    editor.confirm_exit = false;
                    redraw_prompt(&mut editor, shell);
                }
                _ => {}
            }
            continue;
        }
        let picker_open = shell.key_picker_open() && !modal_active;
        if picker_open {
            match key {
                Key::CtrlC | Key::CtrlD => {
                    editor.completion_open = false;
                    editor.confirm_exit = true;
                    redraw_prompt(&mut editor, shell);
                }
                Key::Escape => {
                    shell.cancel_key_picker();
                    redraw_prompt(&mut editor, shell);
                }
                Key::Up => {
                    editor.picker_selected = editor.picker_selected.saturating_sub(1);
                    redraw_prompt(&mut editor, shell);
                }
                Key::Down => {
                    let len = shell.provider_keys().len();
                    if len > 0 && editor.picker_selected + 1 < len {
                        editor.picker_selected += 1;
                    }
                    redraw_prompt(&mut editor, shell);
                }
                Key::Enter => {
                    if let Some(info) = shell
                        .provider_keys()
                        .get(editor.picker_selected)
                        .cloned()
                    {
                        let line = format!("/key {}", info.key);
                        if submit_cli_line(shell, &mut editor, &line) {
                            break 'main;
                        }
                    }
                }
                _ => {}
            }
        } else {
        match key {
            Key::CtrlC | Key::CtrlD => {
                editor.completion_open = false;
                editor.confirm_exit = true;
                redraw_prompt(&mut editor, shell);
            }
            Key::Escape => {
                if editor.completion_open {
                    editor.completion_open = false;
                } else {
                    editor.buffer.clear();
                }
                redraw_prompt(&mut editor, shell);
            }
            Key::Tab => {
                if !modal_active && completion_eligible(&editor.buffer) {
                    if editor.completion_open {
                        let matches = completion_matches(&editor.buffer);
                        if matches.len() == 1 {
                            editor.buffer = matches[0].name.to_string();
                            editor.completion_open = false;
                        }
                    } else {
                        editor.completion_open = true;
                    }
                    redraw_prompt(&mut editor, shell);
                }
            }
            Key::Enter => {
                let line = editor.take_buffer();
                if submit_cli_line(shell, &mut editor, &line) {
                    break 'main;
                }
            }
            Key::Backspace => {
                if !editor.buffer.is_empty() {
                    editor.buffer.pop();
                    if editor.completion_open && !completion_eligible(&editor.buffer) {
                        editor.completion_open = false;
                    }
                    redraw_prompt(&mut editor, shell);
                }
            }
            Key::Char(ch) => {
                editor.buffer.push(ch);
                if editor.completion_open && !completion_eligible(&editor.buffer) {
                    editor.completion_open = false;
                }
                redraw_prompt(&mut editor, shell);
            }
            Key::Up | Key::Down => {}
        }
        }
        if allow_tui && active_ui_plugin(manager).is_some() {
            editor.clear_block();
            outcome = CliOutcome::UiAvailable;
            break 'main;
        }
    }

    if outcome == CliOutcome::Finished {
        print!("\r\n");
        let _ = io::stdout().flush();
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
    render_pipe_prompt(shell);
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
        match ui_rx.recv_timeout(Duration::from_millis(40)) {
            Ok(UiEvent::Line(None)) => break,
            Ok(UiEvent::Fs(event)) => {
                let before = card_key(shell);
                let response = shell.handle_fs(event);
                let after = card_key(shell);
                if !response.messages.is_empty() || before != after {
                    println!();
                    print_entries(&response.messages);
                    print_new_consent_card(shell, before, after);
                    render_pipe_prompt(shell);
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
                render_pipe_prompt(shell);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let response = shell.pump_events();
                if !response.messages.is_empty() {
                    print_entries(&response.messages);
                    render_pipe_prompt(shell);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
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
        let _ = shell.pump_events();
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
                    UiActionKind::SelectTab => {
                        if let Ok(session_id) = action.text.trim().parse::<u64>() {
                            shell.activate_tab(session_id);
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
            "--version" | "-V" => {
                println!(
                    "microchat {}+{}",
                    env!("CARGO_PKG_VERSION"),
                    env!("MICROCHAT_BUILD_HASH")
                );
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
