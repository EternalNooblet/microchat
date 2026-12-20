use crate::completion::{
    apply_replacement, completion_suffix, compute_completions, longest_common_prefix,
    CompletionCandidate, CompletionKind,
};
use crate::input::LineInput;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use microchat_sdk::{
    UiAction, UiConsentCard, UiDecision, UiProviderKeyInfo, UiSecretPrompt, UiSnapshot,
    UiTranscriptKind,
};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph,
};
use ratatui::{Frame, Terminal};
use ratatui_crossterm::CrosstermBackend;
use std::collections::HashMap;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

pub type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

const TICK_INTERVAL: Duration = Duration::from_millis(50);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const CONSENT_PROMPT: &str = "Accept [y] / Deny [n] / later [Enter]:";
const INPUT_HINT: &str =
    "Tab complete commands & paths · ↑↓ history · PgUp/PgDn scroll · Enter send · F2 panels · Ctrl-C twice to exit";

#[derive(Clone, Debug)]
struct CompletionMenu {
    token_start: usize,
    token_end: usize,
    candidates: Vec<CompletionCandidate>,
    selected: usize,
}

#[derive(Clone, Debug, Default)]
struct TabDraft {
    input: LineInput,
    completion: Option<CompletionMenu>,
    notice: Option<String>,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
}

pub struct App {
    input: LineInput,
    completion: Option<CompletionMenu>,
    confirm_exit: bool,
    notice: Option<String>,
    last_consent_hash: Option<String>,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    tab_drafts: HashMap<u64, TabDraft>,
    active_session: Option<u64>,
    tick: u64,
    transcript_auto_follow: bool,
    transcript_scroll: usize,
    transcript_viewport: usize,
    transcript_total: usize,
    panels_visible: bool,
    cwd: String,
    key_picker_selected: usize,
    key_picker_was_open: bool,
    key_picker_keys: Vec<UiProviderKeyInfo>,
}

impl App {
    pub fn new() -> Self {
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".to_string());
        Self {
            input: LineInput::new(),
            completion: None,
            confirm_exit: false,
            notice: None,
            last_consent_hash: None,
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            tab_drafts: HashMap::new(),
            active_session: None,
            tick: 0,
            transcript_auto_follow: true,
            transcript_scroll: 0,
            transcript_viewport: 0,
            transcript_total: 0,
            panels_visible: false,
            cwd,
            key_picker_selected: 0,
            key_picker_was_open: false,
            key_picker_keys: Vec::new(),
        }
    }

    pub fn step(
        &mut self,
        terminal: &mut TuiTerminal,
        snapshot: &UiSnapshot,
    ) -> io::Result<UiAction> {
        self.sync_tab(snapshot);
        self.sync_consent(snapshot);
        self.sync_key_picker(snapshot);
        let deadline = Instant::now() + TICK_INTERVAL;
        let mut dirty = true;
        loop {
            if dirty {
                terminal.draw(|frame| self.render(frame, snapshot))?;
                dirty = false;
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(UiAction::tick());
            }
            let timeout = deadline.saturating_duration_since(now);
            if !event::poll(timeout)? {
                return Ok(UiAction::tick());
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Some(action) = self.handle_key(key, snapshot) {
                        return Ok(action);
                    }
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                Event::Paste(text) => {
                    let key_picker_active = snapshot.key_picker_open
                        && snapshot.consent.is_none()
                        && snapshot.secret_prompt.is_none();
                    if !self.confirm_exit && !key_picker_active {
                        let cleaned = sanitize_paste(&text);
                        if !cleaned.is_empty() {
                            self.input.insert_str(&cleaned);
                            self.completion = None;
                            self.notice = None;
                            self.history_index = None;
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn sync_tab(&mut self, snapshot: &UiSnapshot) {
        let session = snapshot.session_id;
        if self.active_session == Some(session) {
            return;
        }
        if let Some(previous) = self.active_session {
            let draft = self.take_current_draft();
            self.tab_drafts.insert(previous, draft);
        }
        let draft = self.tab_drafts.remove(&session).unwrap_or_default();
        self.restore_draft(draft);
        self.active_session = Some(session);
    }

    fn take_current_draft(&mut self) -> TabDraft {
        TabDraft {
            input: std::mem::take(&mut self.input),
            completion: self.completion.take(),
            notice: self.notice.take(),
            history: std::mem::take(&mut self.history),
            history_index: self.history_index.take(),
            history_draft: std::mem::take(&mut self.history_draft),
        }
    }

    fn restore_draft(&mut self, draft: TabDraft) {
        self.input = draft.input;
        self.completion = draft.completion;
        self.notice = draft.notice;
        self.history = draft.history;
        self.history_index = draft.history_index;
        self.history_draft = draft.history_draft;
    }

    fn spinner(&self) -> &'static str {
        SPINNER[(self.tick as usize) % SPINNER.len()]
    }

    fn sync_consent(&mut self, snapshot: &UiSnapshot) {
        let current = if let Some(card) = snapshot.consent.as_ref() {
            Some(card.hash.clone())
        } else {
            snapshot
                .secret_prompt
                .as_ref()
                .map(|prompt| format!("secret:{}", prompt.key))
        };
        if current != self.last_consent_hash {
            self.input.clear();
            self.completion = None;
            self.confirm_exit = false;
            self.notice = None;
            self.history_index = None;
            self.history_draft.clear();
            self.last_consent_hash = current;
        }
    }

    fn sync_key_picker(&mut self, snapshot: &UiSnapshot) {
        if !snapshot.key_picker_open {
            self.key_picker_was_open = false;
            self.key_picker_selected = 0;
            self.key_picker_keys.clear();
            return;
        }
        let changed =
            !self.key_picker_was_open || self.key_picker_keys != snapshot.provider_keys;
        if changed {
            self.key_picker_selected = 0;
            self.key_picker_keys = snapshot.provider_keys.clone();
        }
        self.key_picker_was_open = true;
        if self.key_picker_selected >= self.key_picker_keys.len() {
            self.key_picker_selected = 0;
        }
        self.completion = None;
    }

    fn handle_key(&mut self, key: KeyEvent, snapshot: &UiSnapshot) -> Option<UiAction> {
        self.sync_tab(snapshot);
        self.sync_key_picker(snapshot);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let consent_active = snapshot.consent.is_some() || snapshot.secret_prompt.is_some();
        let key_picker_active = snapshot.key_picker_open && !consent_active;

        if self.confirm_exit {
            match key.code {
                KeyCode::Char(ch) if ctrl && matches!(ch.to_ascii_lowercase(), 'c' | 'd') => {
                    return Some(UiAction::quit());
                }
                KeyCode::Esc => {
                    self.confirm_exit = false;
                }
                _ => {}
            }
            return None;
        }

        if ctrl {
            if let KeyCode::Char(ch) = key.code {
                if matches!(ch.to_ascii_lowercase(), 'c' | 'd') {
                    self.confirm_exit = true;
                    self.completion = None;
                    self.notice = None;
                    return None;
                }
            }
        }

        if key_picker_active {
            let len = snapshot.provider_keys.len();
            match key.code {
                KeyCode::Up => {
                    if len > 0 {
                        let current = self.key_picker_selected.min(len - 1);
                        self.key_picker_selected = (current + len - 1) % len;
                    }
                    return None;
                }
                KeyCode::Down => {
                    if len > 0 {
                        let current = self.key_picker_selected.min(len - 1);
                        self.key_picker_selected = (current + 1) % len;
                    }
                    return None;
                }
                KeyCode::Enter => {
                    if len > 0 {
                        let selected = self.key_picker_selected.min(len - 1);
                        let info = &snapshot.provider_keys[selected];
                        self.completion = None;
                        self.notice = None;
                        return Some(UiAction::submit(format!("/key {}", info.key)));
                    }
                    return None;
                }
                KeyCode::Esc => {
                    self.completion = None;
                    self.notice = None;
                    return Some(UiAction::submit(""));
                }
                _ => return None,
            }
        }

        if !consent_active && ctrl {
            match key.code {
                KeyCode::PageUp => return self.cycle_tab(snapshot, false),
                KeyCode::PageDown => return self.cycle_tab(snapshot, true),
                _ => {}
            }
        }

        if !consent_active {
            if let Some(action) = self.handle_scroll_key(key) {
                return Some(action);
            }
        }

        match key.code {
            KeyCode::F(2) => {
                self.panels_visible = !self.panels_visible;
                None
            }
            KeyCode::Tab | KeyCode::BackTab => {
                if !consent_active {
                    let back = matches!(key.code, KeyCode::BackTab)
                        || key.modifiers.contains(KeyModifiers::SHIFT);
                    self.handle_tab(snapshot, back);
                }
                None
            }
            KeyCode::Up => {
                if !consent_active {
                    if let Some(menu) = self.completion.as_mut() {
                        if !menu.candidates.is_empty() {
                            menu.selected =
                                (menu.selected + menu.candidates.len() - 1) % menu.candidates.len();
                        }
                    } else {
                        self.history_up();
                    }
                }
                None
            }
            KeyCode::Down => {
                if !consent_active {
                    if let Some(menu) = self.completion.as_mut() {
                        if !menu.candidates.is_empty() {
                            menu.selected = (menu.selected + 1) % menu.candidates.len();
                        }
                    } else {
                        self.history_down();
                    }
                }
                None
            }
            KeyCode::Enter => {
                if !consent_active && self.completion.is_some() {
                    self.apply_selected_completion();
                    return None;
                }
                self.submit(snapshot)
            }
            KeyCode::Esc => {
                if self.completion.is_some() {
                    self.completion = None;
                    self.notice = None;
                } else {
                    self.input.clear();
                    self.notice = None;
                    self.history_index = None;
                }
                None
            }
            KeyCode::Left => {
                self.close_completion_for_edit();
                self.input.move_left();
                None
            }
            KeyCode::Right => {
                self.close_completion_for_edit();
                self.input.move_right();
                None
            }
            KeyCode::Home => {
                self.close_completion_for_edit();
                self.input.home();
                None
            }
            KeyCode::End => {
                self.close_completion_for_edit();
                self.input.end();
                None
            }
            KeyCode::Backspace => {
                self.close_completion_for_edit();
                self.input.backspace();
                None
            }
            KeyCode::Delete => {
                self.close_completion_for_edit();
                self.input.delete();
                None
            }
            KeyCode::Char(ch) if ctrl => {
                match ch.to_ascii_lowercase() {
                    'a' => {
                        self.close_completion_for_edit();
                        self.input.home();
                    }
                    'e' => {
                        self.close_completion_for_edit();
                        self.input.end();
                    }
                    'u' => {
                        self.close_completion_for_edit();
                        self.input.clear_before();
                    }
                    'k' => {
                        self.close_completion_for_edit();
                        self.input.clear_after();
                    }
                    'w' => {
                        self.close_completion_for_edit();
                        self.input.delete_word_before();
                    }
                    'b' => {
                        self.close_completion_for_edit();
                        self.input.move_left();
                    }
                    'f' => {
                        self.close_completion_for_edit();
                        self.input.move_right();
                    }
                    'h' => {
                        self.close_completion_for_edit();
                        self.input.backspace();
                    }
                    'p' if !consent_active => {
                        self.close_completion_for_edit();
                        self.history_up();
                    }
                    'n' if !consent_active => {
                        self.close_completion_for_edit();
                        self.history_down();
                    }
                    'l' => {}
                    _ => {}
                }
                None
            }
            KeyCode::Char(ch) if !alt => {
                self.close_completion_for_edit();
                self.input.insert_char(ch);
                None
            }
            _ => None,
        }
    }

    fn cycle_tab(&mut self, snapshot: &UiSnapshot, forward: bool) -> Option<UiAction> {
        let tabs = &snapshot.tabs;
        if tabs.len() <= 1 {
            return None;
        }
        let current = tabs
            .iter()
            .position(|tab| tab.active)
            .or_else(|| tabs.iter().position(|tab| tab.session_id == snapshot.session_id))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % tabs.len()
        } else {
            (current + tabs.len() - 1) % tabs.len()
        };
        Some(UiAction::select_tab(tabs[next].session_id.to_string()))
    }

    fn handle_scroll_key(&mut self, key: KeyEvent) -> Option<UiAction> {
        match key.code {
            KeyCode::PageUp => {
                let max_scroll = self
                    .transcript_total
                    .saturating_sub(self.transcript_viewport);
                if self.transcript_auto_follow {
                    self.transcript_scroll = max_scroll;
                    self.transcript_auto_follow = false;
                }
                let page = self.transcript_viewport.saturating_sub(1).max(1);
                self.transcript_scroll = self.transcript_scroll.saturating_sub(page);
            }
            KeyCode::PageDown => {
                let max_scroll = self
                    .transcript_total
                    .saturating_sub(self.transcript_viewport);
                let page = self.transcript_viewport.saturating_sub(1).max(1);
                if !self.transcript_auto_follow {
                    self.transcript_scroll = (self.transcript_scroll + page).min(max_scroll);
                    if self.transcript_scroll >= max_scroll {
                        self.transcript_auto_follow = true;
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn close_completion_for_edit(&mut self) {
        self.completion = None;
        self.notice = None;
        self.history_index = None;
    }

    fn submit(&mut self, snapshot: &UiSnapshot) -> Option<UiAction> {
        let text = self.input.text();
        let consent_active = snapshot.consent.is_some() || snapshot.secret_prompt.is_some();
        if !consent_active && text.trim().is_empty() {
            self.input.clear();
            self.completion = None;
            self.notice = None;
            self.history_index = None;
            return None;
        }
        if !consent_active {
            let entry = text.trim().to_string();
            if self.history.last().map(String::as_str) != Some(entry.as_str()) {
                self.history.push(entry);
                if self.history.len() > 200 {
                    self.history.remove(0);
                }
            }
        }
        self.input.clear();
        self.completion = None;
        self.notice = None;
        self.history_index = None;
        self.history_draft.clear();
        Some(UiAction::submit(text))
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_draft = self.input.text();
                let last = self.history.len() - 1;
                self.history_index = Some(last);
                self.input.set_text(&self.history[last]);
            }
            Some(0) => {}
            Some(index) => {
                self.history_index = Some(index - 1);
                self.input.set_text(&self.history[index - 1]);
            }
        }
    }

    fn history_down(&mut self) {
        match self.history_index {
            None => {}
            Some(index) if index + 1 < self.history.len() => {
                self.history_index = Some(index + 1);
                self.input.set_text(&self.history[index + 1]);
            }
            Some(_) => {
                self.history_index = None;
                let draft = std::mem::take(&mut self.history_draft);
                self.input.set_text(&draft);
            }
        }
    }

    fn handle_tab(&mut self, snapshot: &UiSnapshot, backwards: bool) {
        if let Some(menu) = self.completion.as_mut() {
            if !menu.candidates.is_empty() {
                menu.selected = if backwards {
                    (menu.selected + menu.candidates.len() - 1) % menu.candidates.len()
                } else {
                    (menu.selected + 1) % menu.candidates.len()
                };
            }
            self.notice = None;
            return;
        }

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let result = compute_completions(
            &self.input.text(),
            self.input.cursor,
            &snapshot.commands,
            &snapshot.provider_keys,
            &cwd,
        );
        if result.candidates.is_empty() {
            self.notice = Some("No completions".to_string());
            return;
        }
        if result.candidates.len() == 1 {
            self.apply_candidate(&result.candidates[0], result.token_start, result.token_end);
            return;
        }

        let prefix = longest_common_prefix(&result.candidates);
        let current_token: String = self
            .input
            .chars
            .get(result.token_start..result.token_end)
            .map(|slice| slice.iter().collect())
            .unwrap_or_default();
        self.notice = None;
        if prefix.chars().count() > current_token.chars().count() {
            let (chars, cursor) =
                apply_replacement(&self.input.chars, result.token_start, result.token_end, &prefix);
            self.input.chars = chars;
            self.input.cursor = cursor;
            let next = compute_completions(
                &self.input.text(),
                self.input.cursor,
                &snapshot.commands,
                &snapshot.provider_keys,
                &cwd,
            );
            if next.candidates.is_empty() {
                self.completion = None;
            } else {
                self.completion = Some(CompletionMenu {
                    token_start: next.token_start,
                    token_end: next.token_end,
                    candidates: next.candidates,
                    selected: 0,
                });
            }
        } else {
            self.completion = Some(CompletionMenu {
                token_start: result.token_start,
                token_end: result.token_end,
                candidates: result.candidates,
                selected: 0,
            });
        }
        self.history_index = None;
    }

    fn apply_selected_completion(&mut self) {
        let Some(menu) = self.completion.clone() else {
            return;
        };
        if let Some(candidate) = menu.candidates.get(menu.selected).cloned() {
            self.apply_candidate(&candidate, menu.token_start, menu.token_end);
        } else {
            self.completion = None;
        }
    }

    fn apply_candidate(&mut self, candidate: &CompletionCandidate, start: usize, end: usize) {
        let (mut chars, cursor) =
            apply_replacement(&self.input.chars, start, end, &candidate.replacement);
        let mut cursor = cursor;
        let suffix = completion_suffix(candidate.kind);
        if !suffix.is_empty() && cursor == chars.len() {
            for ch in suffix.chars() {
                chars.push(ch);
                cursor += 1;
            }
        }
        self.input.chars = chars;
        self.input.cursor = cursor;
        self.completion = None;
        self.notice = None;
        self.history_index = None;
    }

    fn render(&mut self, frame: &mut Frame, snapshot: &UiSnapshot) {
        self.sync_tab(snapshot);
        self.sync_key_picker(snapshot);
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        if area.height < 8 {
            let text = "microtui: terminal too small";
            frame.render_widget(
                Paragraph::new(text),
                Rect::new(area.x, area.y, area.width, 1),
            );
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(2),
            Constraint::Length(4),
        ])
        .split(area);
        let header_area = chunks[0];
        let tabs_area = chunks[1];
        let body_area = chunks[2];
        let input_area = chunks[3];

        self.render_header(frame, header_area, snapshot);
        self.render_tabs(frame, tabs_area, snapshot);

        if self.panels_visible && body_area.width >= 92 {
            let body = Layout::horizontal([
                Constraint::Percentage(68),
                Constraint::Percentage(32),
            ])
            .split(body_area);
            self.render_transcript(frame, body[0], snapshot);
            let sidebar = Layout::vertical([
                Constraint::Percentage(55),
                Constraint::Percentage(45),
            ])
            .split(body[1]);
            self.render_plugins(frame, sidebar[0], snapshot);
            self.render_logs(frame, sidebar[1], snapshot);
        } else {
            self.render_transcript(frame, body_area, snapshot);
        }

        self.render_input(frame, input_area, snapshot);

        if snapshot.consent.is_none() && snapshot.secret_prompt.is_none() {
            if !snapshot.key_picker_open {
                if let Some(menu) = self.completion.as_ref() {
                    self.render_completion(frame, area, input_area, menu);
                }
            }
        }
        if snapshot.consent.is_none() && snapshot.secret_prompt.is_none() && snapshot.key_picker_open
        {
            self.render_key_picker(frame, area, snapshot);
        }
        if let Some(card) = snapshot.consent.as_ref() {
            self.render_consent(frame, area, card);
        }
        if let Some(prompt) = snapshot.secret_prompt.as_ref() {
            self.render_secret_prompt(frame, area, prompt);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect, _snapshot: &UiSnapshot) {
        let left = " Microchat ".to_string();
        let right = format!(" {} ", self.cwd);
        let width = area.width as usize;
        let left = truncate_to_width(&left, width);
        let left_width = str_width(&left);
        let mut line = left;
        if left_width < width {
            let remaining = width - left_width;
            let right_text = truncate_left_to_width(&right, remaining);
            let right_width = str_width(&right_text);
            let spaces = remaining.saturating_sub(right_width);
            line.push_str(&" ".repeat(spaces));
            line.push_str(&right_text);
            if str_width(&line) > width {
                line = truncate_to_width(&line, width);
            }
        }
        let style = Style::default()
            .fg(Color::White)
            .bg(Color::Rgb(22, 58, 82))
            .add_modifier(Modifier::BOLD);
        frame.render_widget(Block::new().style(style), area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(line, style))),
            area,
        );
    }

    fn render_tabs(&self, frame: &mut Frame, area: Rect, snapshot: &UiSnapshot) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = area.width as usize;
        frame.render_widget(
            Block::new().style(Style::default().bg(Color::Rgb(18, 22, 30))),
            area,
        );
        let row = Rect::new(area.x, area.y, area.width, 1);
        if snapshot.tabs.is_empty() {
            let label = truncate_to_width(&format!(" Session {}", snapshot.session_id), width);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    label,
                    Style::default().fg(Color::Gray),
                ))),
                row,
            );
            return;
        }

        let tabs = &snapshot.tabs;
        let tab_count = tabs.len();
        let active_index = tabs
            .iter()
            .position(|tab| tab.active)
            .or_else(|| tabs.iter().position(|tab| tab.session_id == snapshot.session_id))
            .unwrap_or(0);
        let nominal = if tab_count == 1 {
            width
        } else {
            (width / tab_count).clamp(4, 24).min(width)
        };
        let capacity = (width / nominal.max(1)).max(1);
        let (start, end) = if tab_count <= capacity {
            (0, tab_count)
        } else {
            let start = active_index
                .saturating_sub(capacity / 2)
                .min(tab_count - capacity);
            (start, start + capacity)
        };

        let spinner = self.spinner();
        let mut spans: Vec<Span> = Vec::new();
        let mut used = 0usize;
        for tab in &tabs[start..end] {
            let remaining = width.saturating_sub(used);
            if remaining == 0 {
                break;
            }
            let budget = nominal.min(remaining);
            let title = if tab.title.trim().is_empty() {
                format!("Session {}", tab.session_id)
            } else {
                tab.title.trim().to_string()
            };
            let marker = if tab.busy { spinner } else { " " };
            let label = if budget >= 4 {
                let title_width = budget - 3;
                format!(" {}{} ", marker, truncate_to_width(&title, title_width))
            } else {
                let text = if tab.busy { spinner } else { title.as_str() };
                truncate_to_width(text, budget)
            };
            let used_width = str_width(&label);
            if used_width == 0 {
                continue;
            }
            let style = if tab.active {
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Rgb(38, 74, 96))
                    .add_modifier(Modifier::BOLD)
            } else if tab.busy {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Gray)
            };
            spans.push(Span::styled(label, style));
            used += used_width;
        }
        if end < tab_count && used < width {
            spans.push(Span::styled("…", Style::default().fg(Color::DarkGray)));
        }
        if spans.is_empty() {
            spans.push(Span::styled(
                truncate_to_width(" Tabs ", width),
                Style::default().fg(Color::Gray),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), row);
    }

    fn render_transcript(&mut self, frame: &mut Frame, area: Rect, snapshot: &UiSnapshot) {
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(area);
        let width = inner.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        for entry in &snapshot.transcript {
            let style = transcript_style(entry.kind);
            for wrapped in wrap_text(&entry.text, width) {
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "No output yet. Type /help or a message.",
                Style::default().fg(Color::DarkGray),
            )));
        }
        let total = lines.len();
        let viewport = inner.height as usize;
        self.transcript_total = total;
        self.transcript_viewport = viewport;
        let max_scroll = total.saturating_sub(viewport);
        if self.transcript_auto_follow {
            self.transcript_scroll = max_scroll;
        } else if self.transcript_scroll >= max_scroll {
            self.transcript_scroll = max_scroll;
            self.transcript_auto_follow = true;
        }
        let scroll = self.transcript_scroll.min(u16::MAX as usize) as u16;
        frame.render_widget(
            Paragraph::new(lines).block(block).scroll((scroll, 0)),
            area,
        );
    }

    fn render_plugins(&self, frame: &mut Frame, area: Rect, snapshot: &UiSnapshot) {
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" Plugins ")
            .title_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        let mut items: Vec<ListItem> = Vec::new();
        for file in &snapshot.files {
            let (marker, color, status) = if file.active {
                ("●", Color::LightGreen, "active".to_string())
            } else if file.identity_disabled {
                ("○", Color::DarkGray, "disabled".to_string())
            } else {
                match file.decision {
                    UiDecision::Pending => ("?", Color::Yellow, "needs consent".to_string()),
                    UiDecision::Denied => ("✕", Color::LightRed, "denied".to_string()),
                    UiDecision::Approved => ("○", Color::Blue, "approved".to_string()),
                }
            };
            let mut text = format!(" {} {} {} — {}", marker, file.identity, file.version, status);
            if file.load_error.is_some() {
                text.push_str(" · load error");
            }
            items.push(ListItem::new(Line::from(Span::styled(
                text,
                Style::default().fg(color),
            ))));
        }
        for active in &snapshot.active_without_file {
            items.push(ListItem::new(Line::from(Span::styled(
                format!(
                    " ● {} {} — running ({})",
                    active.identity, active.version, active.source
                ),
                Style::default().fg(Color::Yellow),
            ))));
        }
        for invalid in &snapshot.invalid_files {
            let name = invalid
                .path
                .rsplit('/')
                .next()
                .unwrap_or(invalid.path.as_str());
            items.push(ListItem::new(Line::from(Span::styled(
                format!(" ! {}: {}", name, invalid.error),
                Style::default().fg(Color::LightRed),
            ))));
        }
        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                " No plugins discovered.",
                Style::default().fg(Color::DarkGray),
            ))));
        }
        frame.render_widget(List::new(items).block(block), area);
    }

    fn render_logs(&self, frame: &mut Frame, area: Rect, snapshot: &UiSnapshot) {
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" Host logs ")
            .title_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        let inner = block.inner(area);
        let width = inner.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        for log in &snapshot.logs {
            let color = if log.level >= 3 {
                Color::LightRed
            } else if log.level == 2 {
                Color::Yellow
            } else {
                Color::DarkGray
            };
            let text = format!("[{}] {}", log.plugin, log.message);
            for wrapped in wrap_text(&text, width) {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(color),
                )));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                " (no host logs)",
                Style::default().fg(Color::DarkGray),
            )));
        }
        let max_lines = inner.height as usize;
        if lines.len() > max_lines {
            lines = lines.split_off(lines.len() - max_lines);
        }
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn render_input(&self, frame: &mut Frame, area: Rect, snapshot: &UiSnapshot) {
        let consent_active = snapshot.consent.is_some() || snapshot.secret_prompt.is_some();
        let border_style = if consent_active {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(if consent_active {
                " Consent answer "
            } else {
                " Message / command "
            })
            .title_style(
                Style::default()
                    .fg(if consent_active {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    })
                    .add_modifier(Modifier::BOLD),
            );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        if consent_active {
            let hint = if snapshot.secret_prompt.is_some() {
                "Enter the API key; input is masked. Submit an empty line to cancel"
            } else {
                "Answer the plugin consent card above: y / n / Enter for later"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_to_width(hint, inner.width as usize),
                    Style::default().fg(Color::DarkGray),
                ))),
                Rect::new(inner.x, inner.y, inner.width, 1),
            );
            return;
        }

        if let Some((x, y)) = render_input_line(
            frame,
            inner.x,
            inner.y,
            inner.width,
            "> ",
            &self.input,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ) {
            frame.set_cursor_position(Position::new(x, y));
        }
        if inner.height >= 2 {
            let (hint, style) = if self.confirm_exit {
                (
                    "Exit microchat? Press Ctrl-C or Ctrl-D again to exit, Esc to cancel."
                        .to_string(),
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else if let Some(activity) = snapshot.activity.as_deref() {
                (
                    format!(" {} {} ", self.spinner(), activity),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else if let Some(notice) = &self.notice {
                (notice.clone(), Style::default().fg(Color::Yellow))
            } else {
                (
                    INPUT_HINT.to_string(),
                    Style::default().fg(Color::DarkGray),
                )
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_to_width(&hint, inner.width as usize),
                    style,
                ))),
                Rect::new(inner.x, inner.y + 1, inner.width, 1),
            );
        }
    }

    fn render_completion(
        &self,
        frame: &mut Frame,
        screen: Rect,
        input_area: Rect,
        menu: &CompletionMenu,
    ) {
        if menu.candidates.is_empty() || input_area.y <= screen.y + 1 {
            return;
        }
        let max_visible = 8usize;
        let visible = menu.candidates.len().min(max_visible);
        let max_width = menu
            .candidates
            .iter()
            .map(|candidate| str_width(&candidate.display) + str_width(&candidate.description) + 6)
            .max()
            .unwrap_or(24);
        let width = (max_width as u16 + 2)
            .min(screen.width.saturating_sub(4))
            .max(20.min(screen.width));
        let max_height = input_area.y.saturating_sub(screen.y + 1);
        let height = (visible as u16 + 2).min(max_height).max(3.min(max_height));
        if height < 3 {
            return;
        }
        let x = input_area.x.min(screen.x + screen.width.saturating_sub(width));
        let y = input_area.y.saturating_sub(height).max(screen.y + 1);
        let popup = Rect::new(x, y, width, height);

        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan))
            .title(" Completions ")
            .title_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        let inner_width = block.inner(popup).width as usize;
        let start = if menu.selected >= visible {
            menu.selected + 1 - visible
        } else {
            0
        };
        let mut items: Vec<ListItem> = Vec::new();
        let text_width = inner_width.saturating_sub(3);
        for candidate in menu.candidates.iter().skip(start).take(visible) {
            let kind_color = match candidate.kind {
                CompletionKind::Command => Color::Yellow,
                CompletionKind::ProviderKey => Color::Magenta,
                CompletionKind::Directory => Color::Cyan,
                CompletionKind::File => Color::LightGreen,
            };
            let display = truncate_to_width(&candidate.display, text_width);
            let used = str_width(&display);
            let desc_width = text_width.saturating_sub(used + 2);
            let description = if desc_width > 0 {
                truncate_to_width(&candidate.description, desc_width)
            } else {
                String::new()
            };
            let mut spans = vec![Span::styled(
                display,
                Style::default()
                    .fg(kind_color)
                    .add_modifier(Modifier::BOLD),
            )];
            if !description.is_empty() {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    description,
                    Style::default().fg(Color::DarkGray),
                ));
            }
            items.push(ListItem::new(Line::from(spans)));
        }
        let list = List::new(items)
            .block(block)
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(38, 74, 96))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        let mut state = ListState::default();
        state.select(Some(menu.selected.saturating_sub(start)));
        frame.render_widget(Clear, popup);
        frame.render_stateful_widget(list, popup, &mut state);
    }

    fn render_key_picker(&self, frame: &mut Frame, screen: Rect, snapshot: &UiSnapshot) {
        let keys = &snapshot.provider_keys;
        let width = 72u16.min(screen.width.saturating_sub(4));
        let desired_height = (keys.len().max(1) as u16).saturating_add(3);
        let height = desired_height.min(screen.height.saturating_sub(2));
        if width < 16 || height < 4 {
            return;
        }
        let x = screen.x + (screen.width - width) / 2;
        let y = screen.y + (screen.height - height) / 2;
        let modal = Rect::new(x, y, width, height);
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Magenta))
            .title(" Provider keys ")
            .title_style(
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            )
            .style(Style::default().bg(Color::Rgb(18, 22, 30)));
        let inner = block.inner(modal);
        frame.render_widget(Clear, modal);
        frame.render_widget(block, modal);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let hint_height = if inner.height >= 2 { 1 } else { 0 };
        let list_height = inner.height.saturating_sub(hint_height);
        let row_width = (inner.width as usize).saturating_sub(3);
        let selected = if keys.is_empty() {
            0
        } else {
            self.key_picker_selected.min(keys.len() - 1)
        };
        let mut items: Vec<ListItem> = Vec::new();
        for info in keys {
            let display_name = info.display_name.trim();
            let label = if display_name.is_empty() {
                "stored key"
            } else {
                display_name
            };
            let status = if info.configured { "set" } else { "missing" };
            let mut spans: Vec<Span> = Vec::new();
            let key_text = truncate_to_width(&info.key, row_width);
            let used = str_width(&key_text);
            spans.push(Span::styled(
                key_text,
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
            let mut remaining = row_width.saturating_sub(used);
            if remaining >= 3 {
                spans.push(Span::raw("  "));
                remaining = remaining.saturating_sub(2);
                let label_text = truncate_to_width(label, remaining);
                let label_used = str_width(&label_text);
                spans.push(Span::styled(
                    label_text,
                    Style::default().fg(Color::White),
                ));
                remaining = remaining.saturating_sub(label_used);
            }
            if remaining >= 3 {
                spans.push(Span::raw("  "));
                remaining = remaining.saturating_sub(2);
                let status_text = truncate_to_width(&format!("[{status}]"), remaining);
                let status_color = if info.configured {
                    Color::LightGreen
                } else {
                    Color::Yellow
                };
                spans.push(Span::styled(
                    status_text,
                    Style::default().fg(status_color),
                ));
            }
            items.push(ListItem::new(Line::from(spans)));
        }
        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                truncate_to_width("No provider keys available.", row_width),
                Style::default().fg(Color::DarkGray),
            ))));
        }
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(38, 74, 96))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        let mut state = ListState::default();
        if !keys.is_empty() {
            state.select(Some(selected));
        }
        frame.render_stateful_widget(
            list,
            Rect::new(inner.x, inner.y, inner.width, list_height),
            &mut state,
        );
        if hint_height > 0 {
            let hint = truncate_to_width(
                "↑/↓ select · Enter open key prompt · Esc cancel",
                inner.width as usize,
            );
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    hint,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ))),
                Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
            );
        }
    }

    fn render_secret_prompt(&self, frame: &mut Frame, screen: Rect, prompt: &UiSecretPrompt) {
        let width = 76u16.min(screen.width.saturating_sub(4));
        let height = 9u16.min(screen.height.saturating_sub(2));
        if width < 16 || height < 5 {
            return;
        }
        let x = screen.x + (screen.width - width) / 2;
        let y = screen.y + (screen.height - height) / 2;
        let modal = Rect::new(x, y, width, height);
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Yellow))
            .title(" API key entry ")
            .title_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .style(Style::default().bg(Color::Rgb(18, 22, 30)));
        let inner = block.inner(modal);
        frame.render_widget(Clear, modal);
        frame.render_widget(block, modal);
        if inner.width == 0 || inner.height < 3 {
            return;
        }
        let width_chars = inner.width as usize;
        let prompt_y = inner.y + inner.height - 2;
        let input_y = inner.y + inner.height - 1;
        let fields_height = prompt_y.saturating_sub(inner.y) as usize;
        let mut lines: Vec<Line> = Vec::new();
        for wrapped in wrap_text(&prompt.label, width_chars) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        lines.push(Line::from(Span::styled(
            "Input is hidden and is not saved to history or transcripts.",
            Style::default().fg(Color::Gray),
        )));
        if lines.len() > fields_height {
            lines.truncate(fields_height);
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(
                inner.x,
                inner.y,
                inner.width,
                fields_height.min(u16::MAX as usize) as u16,
            ),
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(
                    "Enter to save · empty line to cancel · Esc clears input",
                    width_chars,
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect::new(inner.x, prompt_y, inner.width, 1),
        );
        let masked = LineInput {
            chars: vec!['*'; self.input.chars.len()],
            cursor: self.input.cursor,
        };
        if let Some((cursor_x, cursor_y)) = render_input_line(
            frame,
            inner.x,
            input_y,
            inner.width,
            "> ",
            &masked,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ) {
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }

    fn render_consent(&self, frame: &mut Frame, screen: Rect, card: &UiConsentCard) {
        let width = 76u16.min(screen.width.saturating_sub(4));
        let height = 14u16.min(screen.height.saturating_sub(2));
        if width < 16 || height < 7 {
            return;
        }
        let x = screen.x + (screen.width - width) / 2;
        let y = screen.y + (screen.height - height) / 2;
        let modal = Rect::new(x, y, width, height);
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Yellow))
            .title(" Plugin consent required ")
            .title_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .style(Style::default().bg(Color::Rgb(18, 22, 30)));
        let inner = block.inner(modal);
        frame.render_widget(Clear, modal);
        frame.render_widget(block, modal);
        if inner.width == 0 || inner.height < 4 {
            return;
        }

        let prompt_y = inner.y + inner.height - 2;
        let input_y = inner.y + inner.height - 1;
        let fields_height = prompt_y.saturating_sub(inner.y) as usize;
        let width_chars = inner.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            format!("{} {}", card.identity, card.version),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )));
        if !card.description.is_empty() {
            for wrapped in wrap_text(&card.description, width_chars) {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        for field in [
            format!("path: {}", card.path),
            format!("hash: {}", card.hash),
            format!("provides: {}", card.provided),
            format!("requests: {}", card.requested),
        ] {
            for wrapped in wrap_text(&field, width_chars) {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(Color::Cyan),
                )));
            }
        }
        if lines.len() > fields_height {
            lines.truncate(fields_height);
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(
                inner.x,
                inner.y,
                inner.width,
                fields_height.min(u16::MAX as usize) as u16,
            ),
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(CONSENT_PROMPT, width_chars),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect::new(inner.x, prompt_y, inner.width, 1),
        );
        if let Some((cursor_x, cursor_y)) = render_input_line(
            frame,
            inner.x,
            input_y,
            inner.width,
            "> ",
            &self.input,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ) {
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }
}

fn render_input_line(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    prompt: &str,
    input: &LineInput,
    prompt_style: Style,
) -> Option<(u16, u16)> {
    if width == 0 {
        return None;
    }
    let prompt_width = str_width(prompt) as u16;
    let width_usize = width as usize;
    if width_usize <= prompt_width as usize {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(prompt, width_usize),
                prompt_style,
            ))),
            Rect::new(x, y, width, 1),
        );
        return None;
    }
    let available = width_usize - prompt_width as usize;
    let cursor = input.cursor.min(input.chars.len());
    let mut start = 0usize;
    while start < cursor {
        let before_cursor: usize = input.chars[start..cursor]
            .iter()
            .map(|ch| char_width(*ch))
            .sum();
        if before_cursor + 1 <= available {
            break;
        }
        start += 1;
    }
    let before_cursor: usize = input.chars[start..cursor]
        .iter()
        .map(|ch| char_width(*ch))
        .sum();
    let tail: String = input.chars[start..].iter().collect();
    let line = Line::from(vec![
        Span::styled(prompt, prompt_style),
        Span::raw(tail),
    ]);
    frame.render_widget(Paragraph::new(line), Rect::new(x, y, width, 1));
    let cursor_col = (prompt_width as usize + before_cursor)
        .min(width_usize.saturating_sub(1)) as u16;
    Some((x + cursor_col, y))
}

fn transcript_style(kind: UiTranscriptKind) -> Style {
    match kind {
        UiTranscriptKind::Info => Style::default().fg(Color::Reset),
        UiTranscriptKind::Error => Style::default().fg(Color::LightRed),
        UiTranscriptKind::Command => Style::default().fg(Color::Cyan),
        UiTranscriptKind::ChatUser => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        UiTranscriptKind::ChatPlugin => Style::default().fg(Color::LightGreen),
        UiTranscriptKind::Consent => Style::default().fg(Color::LightMagenta),
        UiTranscriptKind::Stats => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
    }
}

fn char_width(ch: char) -> usize {
    if ch == '\t' {
        4
    } else if ch.is_control() {
        0
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

fn str_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

fn truncate_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

fn truncate_left_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let mut reversed = Vec::new();
    let mut used = 1usize;
    for ch in text.chars().rev() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        reversed.push(ch);
        used += w;
    }
    reversed.push('…');
    reversed.into_iter().rev().collect()
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let text = text.replace('\t', "    ");
    let mut out = Vec::new();
    for segment in text.split('\n') {
        if segment.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for ch in segment.chars() {
            let w = char_width(ch);
            if w == 0 {
                current.push(ch);
                continue;
            }
            if used + w > width && !current.is_empty() {
                out.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(ch);
            used += w;
            if used > width {
                out.push(std::mem::take(&mut current));
                used = 0;
            }
        }
        if !current.is_empty() || segment.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn sanitize_paste(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_truncates_by_display_width() {
        assert_eq!(wrap_text("abc", 2), vec!["ab", "c"]);
        assert_eq!(truncate_to_width("abcdef", 3), "abc");
        assert_eq!(truncate_left_to_width("abcdef", 4), "…def");
        assert_eq!(sanitize_paste("a\nb\tc"), "a b c");
        assert!(!App::new().panels_visible);
    }

    #[test]
    fn input_line_scrolls_long_input_to_keep_cursor_visible() {
        let mut input = LineInput::new();
        input.set_text("abcdefghij");
        assert_eq!(input.cursor, 10);
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(12, 3)).expect("test terminal");
        let mut cursor = None;
        terminal
            .draw(|frame| {
                cursor = render_input_line(
                    frame,
                    0,
                    0,
                    10,
                    "> ",
                    &input,
                    Style::default(),
                );
            })
            .unwrap();
        let (x, y) = cursor.expect("cursor");
        assert_eq!(y, 0);
        assert!(x <= 9);
    }

    #[test]
    fn renders_dashboard_and_consent_modal_without_panicking() {
        let mut snapshot = UiSnapshot {
            plugins_dir: "plugins".into(),
            data_dir: "microchat-data".into(),
            session_id: 7,
            commands: vec![microchat_sdk::UiCommandInfo {
                name: "/help".into(),
                args: String::new(),
                description: "show this help".into(),
            }],
            files: vec![microchat_sdk::UiFileInfo {
                path: "plugins/libmicrochat_microtui.so".into(),
                identity: "microchat.microtui".into(),
                version: "0.1.0".into(),
                description: "Rich terminal interface".into(),
                hash: "abc123".into(),
                provided: "ui.shell".into(),
                requested: "(none)".into(),
                decision: UiDecision::Approved,
                identity_disabled: false,
                active: true,
                load_error: None,
            }],
            invalid_files: Vec::new(),
            active_without_file: Vec::new(),
            logs: vec![microchat_sdk::UiLogInfo {
                plugin: "microchat.microtui".into(),
                level: 1,
                message: "initialized".into(),
            }],
            consent: None,
            secret_prompt: None,
            provider_keys: Vec::new(),
            key_picker_open: false,
            transcript: vec![microchat_sdk::UiTranscriptEntry::new(
                UiTranscriptKind::Info,
                "Microchat ready. Type /help for commands.",
            )],
            tabs: Vec::new(),
            activity: None,
        };
        let mut app = App::new();
        app.completion = Some(CompletionMenu {
            token_start: 0,
            token_end: 2,
            candidates: vec![
                CompletionCandidate {
                    replacement: "Cargo.toml".into(),
                    display: "Cargo.toml".into(),
                    description: "file".into(),
                    kind: CompletionKind::File,
                },
                CompletionCandidate {
                    replacement: "Cargo.lock".into(),
                    display: "Cargo.lock".into(),
                    description: "file".into(),
                    kind: CompletionKind::File,
                },
            ],
            selected: 1,
        });

        for (width, height) in [(120, 30), (70, 18), (30, 8)] {
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("test terminal");
            terminal
                .draw(|frame| app.render(frame, &snapshot))
                .unwrap();
        }
        app.panels_visible = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame, &snapshot))
            .unwrap();
        app.panels_visible = false;

        snapshot.consent = Some(UiConsentCard {
            identity: "microchat.pending".into(),
            version: "0.1.0".into(),
            description: "A pending plugin".into(),
            path: "plugins/pending.so".into(),
            hash: "0123456789abcdef".into(),
            provided: "chat.message".into(),
            requested: "model.call".into(),
        });
        app.sync_consent(&snapshot);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame, &snapshot))
            .unwrap();

        snapshot.consent = None;
        snapshot.secret_prompt = Some(UiSecretPrompt {
            key: "demo".into(),
            label: "API key for demo".into(),
        });
        app.sync_consent(&snapshot);
        app.input.set_text("synthetic-secret");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame, &snapshot))
            .unwrap();
        let action = app.submit(&snapshot).expect("secret submit");
        assert_eq!(action.text, "synthetic-secret");
        assert!(app.history.is_empty());
        assert!(app.input.text().is_empty());
    }

    fn picker_snapshot() -> UiSnapshot {
        UiSnapshot {
            plugins_dir: "plugins".into(),
            data_dir: "microchat-data".into(),
            session_id: 1,
            commands: Vec::new(),
            files: Vec::new(),
            invalid_files: Vec::new(),
            active_without_file: Vec::new(),
            logs: Vec::new(),
            consent: None,
            secret_prompt: None,
            provider_keys: vec![
                UiProviderKeyInfo {
                    key: "anthropic".into(),
                    provider_id: "anthropic".into(),
                    display_name: "Anthropic".into(),
                    configured: true,
                },
                UiProviderKeyInfo {
                    key: "openrouter".into(),
                    provider_id: "openrouter".into(),
                    display_name: String::new(),
                    configured: false,
                },
            ],
            key_picker_open: true,
            transcript: Vec::new(),
            tabs: Vec::new(),
            activity: None,
        }
    }

    #[test]
    fn key_picker_navigates_selects_and_cancels() {
        let mut snapshot = picker_snapshot();
        let mut app = App::new();
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

        assert_eq!(app.handle_key(down, &snapshot), None);
        assert_eq!(app.key_picker_selected, 1);
        assert_eq!(app.handle_key(down, &snapshot), None);
        assert_eq!(app.key_picker_selected, 0);
        assert_eq!(app.handle_key(up, &snapshot), None);
        assert_eq!(app.key_picker_selected, 1);

        let action = app.handle_key(enter, &snapshot).expect("enter action");
        assert_eq!(action, UiAction::submit("/key openrouter"));

        let action = app.handle_key(esc, &snapshot).expect("esc action");
        assert_eq!(action, UiAction::submit(""));

        let char_key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.handle_key(char_key, &snapshot), None);
        assert!(app.input.text().is_empty());
        assert_eq!(app.key_picker_selected, 1);

        snapshot.provider_keys.truncate(1);
        app.sync_key_picker(&snapshot);
        assert_eq!(app.key_picker_selected, 0);

        snapshot.key_picker_open = false;
        app.sync_key_picker(&snapshot);
        assert!(!app.key_picker_was_open);
        snapshot.key_picker_open = true;
        app.sync_key_picker(&snapshot);
        assert_eq!(app.key_picker_selected, 0);
    }

    #[test]
    fn renders_key_picker_without_panicking_and_respects_modal_precedence() {
        let mut snapshot = picker_snapshot();
        let mut app = App::new();
        app.completion = Some(CompletionMenu {
            token_start: 0,
            token_end: 5,
            candidates: vec![CompletionCandidate {
                replacement: "anthropic".into(),
                display: "anthropic".into(),
                description: "Anthropic — key set".into(),
                kind: CompletionKind::ProviderKey,
            }],
            selected: 0,
        });
        for (width, height) in [(100, 24), (30, 8), (16, 6)] {
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("test terminal");
            terminal
                .draw(|frame| app.render(frame, &snapshot))
                .unwrap();
        }
        assert!(app.completion.is_none());

        snapshot.secret_prompt = Some(UiSecretPrompt {
            key: "demo".into(),
            label: "API key for demo".into(),
        });
        app.sync_consent(&snapshot);
        app.input.set_text("secret");
        let action = app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &snapshot)
            .expect("secret submit");
        assert_eq!(action, UiAction::submit("secret"));
    }

    fn tab_snapshot() -> UiSnapshot {
        UiSnapshot {
            plugins_dir: "plugins".into(),
            data_dir: "microchat-data".into(),
            session_id: 7,
            commands: Vec::new(),
            files: Vec::new(),
            invalid_files: Vec::new(),
            active_without_file: Vec::new(),
            logs: Vec::new(),
            consent: None,
            secret_prompt: None,
            provider_keys: Vec::new(),
            key_picker_open: false,
            transcript: vec![
                microchat_sdk::UiTranscriptEntry::new(UiTranscriptKind::ChatUser, "hello"),
                microchat_sdk::UiTranscriptEntry::new(UiTranscriptKind::ChatPlugin, "hi there"),
                microchat_sdk::UiTranscriptEntry::new(UiTranscriptKind::Stats, "demo · 12ms"),
            ],
            tabs: vec![
                microchat_sdk::UiTabInfo {
                    session_id: 7,
                    title: "Session 1".into(),
                    active: true,
                    busy: false,
                },
                microchat_sdk::UiTabInfo {
                    session_id: 8,
                    title: "Session 2".into(),
                    active: false,
                    busy: true,
                },
            ],
            activity: Some("Waiting for Demo".into()),
        }
    }

    fn rendered_text(app: &mut App, snapshot: &UiSnapshot, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame, snapshot))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                if let Some(cell) = buffer.cell(Position::new(x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_tab_bar_busy_markers_and_activity_spinner() {
        let snapshot = tab_snapshot();
        let mut app = App::new();
        let first = rendered_text(&mut app, &snapshot, 100, 24);
        let rows: Vec<&str> = first.lines().collect();
        assert!(rows[1].contains("Session 1"));
        assert!(rows[1].contains("Session 2"));
        assert!(SPINNER.iter().any(|spinner| rows[1].contains(spinner)));
        assert!(first.contains("Waiting for Demo"));

        let second = rendered_text(&mut app, &snapshot, 100, 24);
        assert_ne!(first, second);
    }

    #[test]
    fn ctrl_page_keys_cycle_tabs_and_respect_modals() {
        let mut snapshot = tab_snapshot();
        snapshot.tabs.push(microchat_sdk::UiTabInfo {
            session_id: 9,
            title: "Session 3".into(),
            active: false,
            busy: false,
        });
        let mut app = App::new();
        app.sync_tab(&snapshot);
        let down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL);
        let up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL);

        assert_eq!(
            app.handle_key(down, &snapshot),
            Some(UiAction::select_tab("8"))
        );
        assert_eq!(
            app.handle_key(up, &snapshot),
            Some(UiAction::select_tab("9"))
        );

        snapshot.tabs[0].active = false;
        snapshot.tabs[1].active = true;
        assert_eq!(
            app.handle_key(down, &snapshot),
            Some(UiAction::select_tab("9"))
        );
        assert_eq!(
            app.handle_key(up, &snapshot),
            Some(UiAction::select_tab("7"))
        );

        let plain = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(app.handle_key(plain, &snapshot), None);

        snapshot.tabs.truncate(1);
        assert_eq!(app.handle_key(down, &snapshot), None);

        let mut modal = tab_snapshot();
        modal.tabs.push(microchat_sdk::UiTabInfo {
            session_id: 9,
            title: "Session 3".into(),
            active: false,
            busy: false,
        });
        modal.consent = Some(UiConsentCard {
            identity: "microchat.pending".into(),
            version: "0.1.0".into(),
            description: "pending".into(),
            path: "plugins/pending.so".into(),
            hash: "abc".into(),
            provided: "chat.message".into(),
            requested: "model.call".into(),
        });
        assert_eq!(app.handle_key(down, &modal), None);
        modal.consent = None;
        modal.secret_prompt = Some(UiSecretPrompt {
            key: "demo".into(),
            label: "API key".into(),
        });
        assert_eq!(app.handle_key(down, &modal), None);
        modal.secret_prompt = None;
        modal.key_picker_open = true;
        assert_eq!(app.handle_key(down, &modal), None);
    }

    #[test]
    fn preserves_input_completion_and_history_per_tab() {
        let mut snapshot = tab_snapshot();
        let mut app = App::new();
        app.sync_tab(&snapshot);
        app.input.set_text("draft one");
        app.input.cursor = 3;
        app.completion = Some(CompletionMenu {
            token_start: 0,
            token_end: 3,
            candidates: vec![CompletionCandidate {
                replacement: "draft".into(),
                display: "draft".into(),
                description: "draft".into(),
                kind: CompletionKind::File,
            }],
            selected: 0,
        });
        app.notice = Some("notice one".into());
        app.history = vec!["older".into()];
        app.history_index = Some(0);
        app.history_draft = "unfinished".into();

        snapshot.session_id = 8;
        snapshot.tabs[0].active = false;
        snapshot.tabs[1].active = true;
        app.sync_tab(&snapshot);
        assert!(app.input.text().is_empty());
        assert_eq!(app.input.cursor, 0);
        assert!(app.completion.is_none());
        assert!(app.notice.is_none());
        assert!(app.history.is_empty());
        assert!(app.history_index.is_none());
        assert!(app.history_draft.is_empty());

        app.input.set_text("draft two");
        let action = app.submit(&snapshot).expect("submit");
        assert_eq!(action, UiAction::submit("draft two"));
        assert!(app.input.text().is_empty());
        assert_eq!(app.history, vec!["draft two"]);

        snapshot.session_id = 7;
        snapshot.tabs[0].active = true;
        snapshot.tabs[1].active = false;
        app.sync_tab(&snapshot);
        assert_eq!(app.input.text(), "draft one");
        assert_eq!(app.input.cursor, 3);
        assert!(app.completion.is_some());
        assert_eq!(app.notice.as_deref(), Some("notice one"));
        assert_eq!(app.history, vec!["older"]);
        assert_eq!(app.history_index, Some(0));
        assert_eq!(app.history_draft, "unfinished");

        snapshot.session_id = 8;
        snapshot.tabs[0].active = false;
        snapshot.tabs[1].active = true;
        app.sync_tab(&snapshot);
        assert!(app.input.text().is_empty());
        assert_eq!(app.history, vec!["draft two"]);
    }

    #[test]
    fn stats_rendering_and_small_terminal_layout_do_not_panic() {
        let mut snapshot = tab_snapshot();
        snapshot.tabs[0].title = "A very long active session title that must truncate".into();
        snapshot.tabs[1].title = "Another very long busy session title".into();
        snapshot.activity = Some("Waiting for a very long plugin response label".into());
        let mut app = App::new();
        app.panels_visible = true;
        for (width, height) in [
            (120, 30),
            (70, 18),
            (40, 10),
            (30, 8),
            (12, 8),
            (8, 8),
            (4, 8),
            (2, 8),
            (1, 8),
            (1, 1),
        ] {
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("test terminal");
            terminal
                .draw(|frame| app.render(frame, &snapshot))
                .unwrap();
        }
        assert_eq!(
            transcript_style(UiTranscriptKind::Stats),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC)
        );
        let rendered = rendered_text(&mut App::new(), &snapshot, 100, 24);
        assert!(rendered.contains("demo · 12ms"));
    }
}
