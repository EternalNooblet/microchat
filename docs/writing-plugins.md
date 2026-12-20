# Writing plugins

Microchat plugins are native Rust libraries (`cdylib`) loaded at runtime by the host. A plugin implements `microchat_sdk::Plugin` and exports the C ABI with `microchat_sdk::export_plugin!`.

## Minimal chat plugin

Add `microchat-sdk` as a dependency and set the crate type to `cdylib`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
microchat-sdk = { path = "../../crates/microchat-sdk" }
```

```rust
use microchat_sdk::*;

struct EchoChat;

impl Plugin for EchoChat {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => {
                let text = String::from_utf8_lossy(ctx.input);
                Ok(format!("echo: {text}").into_bytes())
            }
            _ => Err(PluginError::new(STATUS_UNSUPPORTED, "unsupported request")),
        }
    }
}

export_plugin!(
    plugin: EchoChat,
    name: "microchat.echo-chat",
    version: "0.1.0",
    description: "Echoes chat messages",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);
```

`export_plugin!` embeds metadata in the `.microchat.meta` section and exports the ABI entry points with panic containment. Responses are limited to `MAX_RESPONSE_BYTES`; inputs to `MAX_INPUT_BYTES`.

## Capabilities

A plugin declares the capabilities it provides:

- `CAP_CHAT_MESSAGE` (`chat.message`, method `METHOD_CHAT_SEND`) — receives chat input in `ctx.input` and returns a reply as bytes.
- `CAP_UI_SHELL` (`ui.shell`, method `METHOD_UI_TICK`) — renders a full-screen terminal UI driven by the host.

UI plugins receive an encoded `UiSnapshot` on every tick and return an encoded `UiAction` (`Tick`, `Submit`, or `Quit`). Use `decode_ui_snapshot` / `encode_ui_action` from the SDK. The host still performs all commands, consent decisions, and plugin management, so UI plugins need no host permissions for those.

## Permissions and host calls

A plugin must declare host permissions in `requested` before using the matching host capability:

| Permission | Host capability | Purpose |
| --- | --- | --- |
| `PERM_MODEL` | `HOST_CAP_MODEL` | Call the host model runtime |
| `PERM_HTTP` | `HOST_CAP_HTTP` | Make HTTP requests |
| `PERM_FILESYSTEM` | `HOST_CAP_FILESYSTEM` | Access files |
| `PERM_TERMINAL` | `HOST_CAP_TERMINAL` | Run terminal commands |
| `PERM_SECRETS` | `HOST_CAP_SECRETS` | Read secrets |
| `PERM_STORAGE` | `HOST_CAP_STORAGE` | Persistent key/value storage |

The host enforces these on every call and shows them to the user on the consent card. Encode payloads with `encode_parts` and decode results with `decode_parts`. `ctx.host.call_blocking(ctx.invocation_id, HOST_CAP_MODEL, &payload)` handles polling and cancellation; lower-level `call_start` / `call_poll` / `call_cancel` calls are also available. `host.log(level, message)` writes to the host log.

## Loading and consent

The host watches the plugins directory and loads new or changed libraries automatically, without a restart. A new plugin file stays pending until the user approves it; approval is recorded by content hash, and disabled plugins stay off for that identity. State is stored in `<data-dir>/state.tsv`. The plain CLI and the TUI show an inline consent card with Accept, Deny, and later choices.

## Metadata limits

- `name`: up to 63 chars, `[A-Za-z0-9._-/]`
- `version`: up to 31 chars, `[A-Za-z0-9._+-]`
- `description`: up to 159 chars, single line
- ABI version defaults to `ABI_VERSION`; pass `abi_version: N` to override
