mod completion;
mod input;
mod ui;

use crossterm::cursor::{Hide, Show};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use microchat_sdk::*;
use ratatui::Terminal;
use ratatui_crossterm::CrosstermBackend;
use std::io::{self, Write};
use ui::{App, TuiTerminal};

struct TuiScreen {
    terminal: TuiTerminal,
}

impl TuiScreen {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            Hide
        ) {
            let _ = disable_raw_mode();
            let _ = execute!(stdout, LeaveAlternateScreen, DisableBracketedPaste, Show);
            return Err(error);
        }
        let backend = CrosstermBackend::new(io::stdout());
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(error) => {
                let _ = disable_raw_mode();
                let _ = execute!(
                    io::stdout(),
                    LeaveAlternateScreen,
                    DisableBracketedPaste,
                    Show
                );
                Err(error)
            }
        }
    }
}

impl Drop for TuiScreen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, DisableBracketedPaste, Show);
        let _ = self.terminal.show_cursor();
        let _ = stdout.flush();
    }
}

struct MicroTui {
    app: App,
    screen: Option<TuiScreen>,
}

impl Plugin for MicroTui {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "microtui initialized");
        Ok(Self {
            app: App::new(),
            screen: None,
        })
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_UI_SHELL, METHOD_UI_TICK) => {
                let snapshot = decode_ui_snapshot(ctx.input)
                    .map_err(|_| PluginError::invalid_argument("malformed ui snapshot"))?;
                if self.screen.is_none() {
                    let screen = TuiScreen::enter().map_err(|error| {
                        PluginError::error(format!("failed to enter terminal: {error}"))
                    })?;
                    ctx.host.log(1, "microtui terminal entered");
                    self.screen = Some(screen);
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let screen = self.screen.as_mut().expect("screen initialized");
                    self.app.step(&mut screen.terminal, &snapshot)
                }));
                match result {
                    Ok(Ok(action)) => Ok(encode_ui_action(&action)),
                    Ok(Err(error)) => {
                        if let Some(screen) = self.screen.take() {
                            drop(screen);
                            ctx.host.log(1, "microtui terminal restored");
                        }
                        Err(PluginError::error(format!("terminal ui error: {error}")))
                    }
                    Err(payload) => {
                        if let Some(screen) = self.screen.take() {
                            drop(screen);
                            ctx.host.log(1, "microtui terminal restored after panic");
                        }
                        std::panic::resume_unwind(payload);
                    }
                }
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "microtui only supports ui.shell/tick",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        if let Some(screen) = self.screen.take() {
            drop(screen);
            host.log(1, "microtui terminal restored");
        }
        host.log(1, "microtui shutdown");
    }
}

impl Drop for MicroTui {
    fn drop(&mut self) {
        self.screen.take();
    }
}

export_plugin!(
    plugin: MicroTui,
    name: "microchat.microtui",
    version: env!("CARGO_PKG_VERSION"),
    description: "Rich terminal interface for the Microchat harness",
    provided: CAP_UI_SHELL,
    requested: 0
);
