# Microchat

Native Rust AI harness with in-process native plugins. The `microchat` host binary is the only OS process; plugins are Rust `cdylib` libraries loaded and unloaded with `dlopen`/`dlclose`.

![microtui running in the Microchat terminal interface](docs/images/microtui-default.png)

## Build and test

```sh
cargo build --workspace
cargo test --workspace
```

## Run

Build the sample plugins, copy them into the default plugins directory, then start the host with the default directories:

```sh
cargo build --workspace
cp target/debug/libmicrochat_echo_chat.so plugins/
cp target/debug/libmicrochat_assistant_chat.so plugins/
cp target/debug/libmicrochat_microtui.so plugins/
cargo run -p microchat-host --bin microchat
```

Arguments:

- `--plugins-dir DIR` — plugin discovery directory (default `plugins`)
- `--data-dir DIR` — host state and runtime data (default `microchat-data`)

The CLI starts with a plain prompt and polls the plugins directory in the background, hot-loading accepted plugins and updates without restarting. New plugins must be accepted before they load. Plain text at the prompt goes to enabled chat plugins; host actions use slash commands (type `/help` for the list). Press Tab after `/` to show and filter command choices, Esc to cancel the current input, and Ctrl-C or Ctrl-D twice to exit. Pending plugins show an inline consent card with Accept, Deny, or later choices. Denied files stay quiet until changed or explicitly accepted.

If `microtui` is approved and enabled in an interactive terminal, the host opens its full-screen TUI instead of the plain prompt. The TUI provides every host command and consent flow, a clean top bar with the current directory, a full-width scrollable chat/output view, optional plugin and log sidebars (`F2`, hidden by default), and bash-style completion for slash commands and existing file paths (`Tab`, arrow keys, `Enter`, `Esc`; paths with spaces are backslash-escaped). Disabling the TUI plugin returns to the plain prompt, and enabling it switches back. Piped or non-terminal sessions keep using the plain prompt.

## Sample plugins

- `echo-chat` (`microchat.echo-chat`) — replies to chat messages with `echo: <message>`. Requests no permissions.
- `assistant-chat` (`microchat.assistant-chat`) — calls the host model capability (requests `model.call`). The built-in model runtime is a stub returning `[model:local] <message>`.
- `microtui` (`microchat.microtui`) — first real UI plugin, providing `ui.shell`: a Ratatui/Crossterm full-screen interface for the host prompt, consent cards, plugin management, logs, chat, and file-path completion. Requests no host permissions; the host executes all commands and state changes from UI actions.

## Workspace

- `crates/microchat-api` — versioned C ABI, FFI-safe types, metadata record, capability and permission constants, shared message/session/storage/error types, and the host-driven `ui.shell` snapshot/action protocol.
- `crates/microchat-sdk` — safe plugin authoring API and `export_plugin!` macro with panic containment.
- `crates/microchat-host` — host kernel library and `microchat` binary, including background plugin watching, session/message routing, the shared host shell (commands, consent, snapshots), and host runtime capabilities.
- `plugins/` — sample feature plugins, including `microtui`.
- `fixtures/` — test fixture plugins used by integration tests.

## UI library choice

`microtui` uses `ratatui` 0.30.2 with only its `std` and `layout-cache` features enabled (built-in widgets stay included; optional macros, calendar, underline-color, serde, and palette extras stay off), plus `ratatui-crossterm` 0.1.2, `crossterm` 0.29, and `unicode-width`. That gives full layout and widgets with the smaller Crossterm-backed dependency set; a release build of the unstripped plugin is about 1.1 MB (about 0.8 MB stripped). A Termion backend would pull fewer crates, but is Unix-only and would require a custom input/event loop, resize handling, and paste support.

## Writing a plugin

Implement `microchat_sdk::Plugin`, then invoke `microchat_sdk::export_plugin!` with the plugin name, version, description, provided capabilities, requested permissions, and optional ABI version. Build the crate as `cdylib`.

Chat plugins provide `CAP_CHAT_MESSAGE`. UI plugins provide `CAP_UI_SHELL` (`ui.shell`) and handle `METHOD_UI_TICK`: decode the `UiSnapshot` passed by the host, draw and handle terminal input, and return a `UiAction` (`Tick`, `Submit`, or `Quit`). The host still owns command execution, consent, and plugin state, so a UI plugin needs no host permissions for those features.

Each plugin is one native library with metadata embedded in the `.microchat.meta` section. Host approval and denial decisions (by content hash) and enabled/disabled identity records are stored in `<data-dir>/state.tsv`.
