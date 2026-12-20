# Microchat

[![CI](https://github.com/EternalNooblet/microchat/actions/workflows/ci.yml/badge.svg)](https://github.com/EternalNooblet/microchat/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows-lightgrey)]()

A lightweight harness that runs AI assistants in a rich TUI chat where everything is a plugin. Add or remove plugins on the fly without restarting the harness. Everything including the plugins is written in Rust.

![microtui running in the Microchat terminal interface](docs/images/microtui-default.png)

## Build and run

```sh
cargo build --workspace
cargo test --workspace
```

Copy the sample plugins into `plugins/` and start the host:

Linux:

```sh
cp target/debug/libmicrochat_echo_chat.so plugins/
cp target/debug/libmicrochat_assistant_chat.so plugins/
cp target/debug/libmicrochat_microtui.so plugins/
cargo run -p microchat-host --bin microchat
```

Windows:

```powershell
copy target\debug\microchat_echo_chat.dll plugins\
copy target\debug\microchat_assistant_chat.dll plugins\
copy target\debug\microchat_microtui.dll plugins\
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

See [docs/writing-plugins.md](docs/writing-plugins.md).
