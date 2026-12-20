# Microchat

A lightweight harness that runs AI assistants in a rich TUI chat where everything is a plugin. Add or remove plugins on the fly without restarting the harness. Everything including the plugins is written in Rust.

![microtui running in the Microchat terminal interface](docs/images/microtui-default.png)

## Build and run

```sh
cargo build --workspace
cargo test --workspace
```

Copy the sample plugins into `plugins/` and start the host:

```sh
cp target/debug/libmicrochat_echo_chat.so plugins/
cp target/debug/libmicrochat_assistant_chat.so plugins/
cp target/debug/libmicrochat_microtui.so plugins/
cargo run -p microchat-host --bin microchat
```

Options:

- `--plugins-dir DIR` — plugin directory (default `plugins`)
- `--data-dir DIR` — state and runtime data (default `microchat-data`)

The CLI provides a plain prompt with slash commands (`/help` lists them), background plugin hot-loading, and inline consent cards for new plugins. When the `microtui` plugin is approved and enabled in a terminal, the host opens a full-screen TUI with the same commands and consent flow, sidebars (`F2`), and path/command completion. Non-terminal sessions use the plain prompt.

## Sample plugins

- `echo-chat` — replies with `echo: <message>`.
- `assistant-chat` — calls the host model capability (built-in stub returns `[model:local] <message>`).
- `microtui` — full-screen terminal UI for the prompt, consent, plugin management, logs, chat, and completion.

## Workspace

- `crates/microchat-api` — C ABI, shared types, capability/permission constants, and UI protocol.
- `crates/microchat-sdk` — plugin authoring API and `export_plugin!` macro.
- `crates/microchat-host` — host library and `microchat` binary.
- `plugins/` — sample feature plugins.
- `fixtures/` — test fixture plugins.

## Writing a plugin

Implement `microchat_sdk::Plugin` and invoke `microchat_sdk::export_plugin!`, building the crate as a `cdylib`.

Chat plugins provide `CAP_CHAT_MESSAGE`. UI plugins provide `CAP_UI_SHELL` and handle `METHOD_UI_TICK` by decoding the host's `UiSnapshot`, rendering input, and returning a `UiAction`. The host owns command execution, consent, and plugin state.

Plugin metadata lives in the `.microchat.meta` section. Approval/denial decisions (by content hash) and enabled state are stored in `<data-dir>/state.tsv`.
