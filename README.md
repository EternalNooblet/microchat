# Microchat

[![CI](https://github.com/EternalNooblet/microchat/actions/workflows/ci.yml/badge.svg)](https://github.com/EternalNooblet/microchat/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows-lightgrey)]()

A lightweight harness that runs AI assistants in a rich TUI chat where everything is a plugin. Add or remove plugins on the fly without restarting the harness. Everything including the plugins is written in Rust.

![Microchat TUI demo showing plugins, completion, provider keys, session tabs, and live plugin consent](docs/images/microtui-demo.gif)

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
cp target/debug/libmicrochat_microproviders.so plugins/
cp target/debug/libmicrochat_provider_opencode_go.so plugins/
cp target/debug/libmicrochat_provider_commandcode_goat.so plugins/
cargo run -p microchat-host --bin microchat
```

Windows:

```powershell
copy target\debug\microchat_echo_chat.dll plugins\
copy target\debug\microchat_assistant_chat.dll plugins\
copy target\debug\microchat_microtui.dll plugins\
copy target\debug\microchat_microproviders.dll plugins\
copy target\debug\microchat_provider_opencode_go.dll plugins\
copy target\debug\microchat_provider_commandcode_goat.dll plugins\
cargo run -p microchat-host --bin microchat
```

Options:

- `--plugins-dir DIR` — plugin directory (default `plugins`)
- `--data-dir DIR` — state and runtime data (default `microchat-data`)
- `--version` — print the version, including the build hash in release builds

The CLI provides a plain prompt with slash commands (`/help` lists them), background plugin hot-loading, and inline consent cards for new plugins. When the `microtui` plugin is approved and enabled in a terminal, the host opens a full-screen TUI with the same commands and consent flow, sidebars (`F2`), and path/command completion. Non-terminal sessions use the plain prompt.

## Releasing

Releases are automatic on every push to `main`; do not edit the workspace version manually. The next version is derived from conventional commits since the latest `vMAJOR.MINOR.PATCH` tag:

- Breaking change (`!` after type/scope, or a `BREAKING CHANGE:` / `BREAKING-CHANGE:` footer) — major
- `feat` — minor
- `fix` and `perf` — patch
- `docs`, `chore`, `test`, `ci`, `build`, `refactor`, `style`, and non-conventional commits — no release

Pushes without a releasable commit publish nothing. Otherwise CI bumps the shared `[workspace.package]` version in `Cargo.toml` (and inherited entries in `Cargo.lock`), commits `chore(release): vX.Y.Z`, tags it as `vX.Y.Z`, builds Linux and Windows packages, and creates a GitHub release. Release assets and binaries include the short build hash: archives are named `microchat-<version>+<short-hash>-<platform>.<ext>`, and `microchat --version` prints `microchat <version>+<short-hash>`. The initial baseline tag is `v0.1.0`.

## Sample plugins

- `echo-chat` — replies with `echo: <message>`.
- `assistant-chat` — calls the host model capability (built-in stub returns `[model:local] <message>`).
- `microtui` — full-screen terminal UI for the prompt, consent, plugin management, logs, chat, and completion.
- `microproviders` — common LLM provider host. It provides `chat.message`, imports approved provider plugins through the host-mediated provider broker, handles API keys, HTTPS, retries, conversation history, provider/model selection, and routes chat.
- `provider-opencode-go` — OpenCode Go provider specifics (OpenCode inference chat completions and session header).
- `provider-commandcode-goat` — CommandCode GOAT provider specifics (CommandCode Provider API chat completions and session header).

## LLM providers

Approve `microchat.microproviders` and any provider plugins you want. Individual provider plugins provide `llm.provider` and request no host permissions; they only work through the approved and enabled `microproviders` plugin. API keys are set through the TUI/CLI prompt and stored in `<data-dir>/secrets`:

- `/key <name>` then enter your API key with hidden input. Completion offers provider key names, and provider ids resolve to their key name (for example `/key opencode-go`).
- `/keys` opens a selectable list of provider keys that can be set or changed, with `set`/`missing` status; choosing one starts `/key <name>`.
- `/providers` lists active providers and whether their key is set.
- `/provider <id>` selects a provider for the current session tab; `/model <id>` overrides its default model. Defaults are `opencode-go` → `deepseek-v4.1-flash` and `commandcode-goat` → `deepseek/deepseek-v4.1-flash`.
- `/new` starts a new session tab inheriting the current tab's provider and model; `Ctrl+PageUp` / `Ctrl+PageDown` cycle tabs. Prompts in different tabs run concurrently in the background, with a progress indicator while the provider is working and a stats line under each reply.

Without `microproviders` enabled, provider plugins remain inert. Disabling or deleting a provider plugin removes it from the provider list immediately.

## Workspace

- `crates/microchat-api` — C ABI, shared types, capability/permission constants, and UI protocol.
- `crates/microchat-sdk` — plugin authoring API and `export_plugin!` macro.
- `crates/microchat-host` — host library and `microchat` binary.
- `plugins/` — sample feature plugins.
- `fixtures/` — test fixture plugins.

## Writing a plugin

See [docs/writing-plugins.md](docs/writing-plugins.md).
