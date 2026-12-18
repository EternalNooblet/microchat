# Microchat

Native Rust AI harness with in-process native plugins. The `microchat` host binary is the only OS process; plugins are Rust `cdylib` libraries loaded and unloaded with `dlopen`/`dlclose`.

## Build and test

```sh
cargo build --workspace
cargo test --workspace
```

## Run

Build the sample plugins, copy them into a plugins directory, then start the host:

```sh
mkdir -p plugins
cp target/debug/libmicrochat_echo_chat.so plugins/
cp target/debug/libmicrochat_assistant_chat.so plugins/
cargo run -p microchat-host --bin microchat -- --plugins-dir plugins --data-dir microchat-data
```

Arguments:

- `--plugins-dir DIR` — plugin discovery directory (default `plugins`)
- `--data-dir DIR` — host state and runtime data (default `microchat-data`)

The menu handles plugin consent/management, generic chat routing, rescanning, and host logs. The CLI also polls the plugins directory in the background and hot-loads accepted plugins and updates without restarting. New plugins must be accepted before they load.

## Sample plugins

- `echo-chat` (`microchat.echo-chat`) — replies to chat messages with `echo: <message>`. Requests no permissions.
- `assistant-chat` (`microchat.assistant-chat`) — calls the host model capability (requests `model.call`). The built-in model runtime is a stub returning `[model:local] <message>`.

## Workspace

- `crates/microchat-api` — versioned C ABI, FFI-safe types, metadata record, capability and permission constants, shared message/session/storage/error types.
- `crates/microchat-sdk` — safe plugin authoring API and `export_plugin!` macro with panic containment.
- `crates/microchat-host` — host kernel library and `microchat` binary, including background plugin watching, session/message routing, and host runtime capabilities.
- `plugins/` — sample feature plugins.
- `fixtures/` — test fixture plugins used by integration tests.

## Writing a plugin

Implement `microchat_sdk::Plugin`, then invoke `microchat_sdk::export_plugin!` with the plugin name, version, description, provided capabilities, requested permissions, and optional ABI version. Build the crate as `cdylib`.

Each plugin is one native library with metadata embedded in the `.microchat.meta` section. Host approval and denial decisions (by content hash) and enabled/disabled identity records are stored in `<data-dir>/state.tsv`.
