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

- `CAP_CHAT_MESSAGE` (`chat.message`, methods `METHOD_CHAT_SEND`, `METHOD_CHAT_CONTROL`, `METHOD_CHAT_START`) — receives chat input in `ctx.input`. `METHOD_CHAT_SEND` returns a reply as bytes synchronously. `METHOD_CHAT_START` starts an asynchronous job quickly and reports progress/completion through the host notification callback (`Host::notify`) as `ChatJobEvent` JSON on `HOST_EVENT_CHAT_JOB`; plugins that do not implement it keep using `METHOD_CHAT_SEND` on a host worker thread.
- `CAP_UI_SHELL` (`ui.shell`, method `METHOD_UI_TICK`) — renders a full-screen terminal UI driven by the host.
- `CAP_LLM_PROVIDER` (`llm.provider`) — marks a pure provider plugin that is invoked by `microproviders` through the host-mediated provider broker (methods `METHOD_PROVIDER_INFO`, `METHOD_PROVIDER_BUILD_REQUEST`, and `METHOD_PROVIDER_PARSE_RESPONSE`). Provider plugins normally request no host permissions and are inert without an enabled `microproviders` plugin; they receive normalized JSON payloads defined in `microchat-api` and never receive raw API keys.

UI plugins receive an encoded `UiSnapshot` on every tick and return an encoded `UiAction` (`Tick`, `Submit`, `SelectTab`, or `Quit`). Snapshots include per-tab transcripts, tabs/busy flags, the active tab's activity label, and transcript entries (including `Stats` lines). Use `decode_ui_snapshot` / `encode_ui_action` from the SDK. The host still performs all commands, consent decisions, and plugin management, so UI plugins need no host permissions for those.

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
| `PERM_PROVIDERS` | `HOST_CAP_PROVIDER` | List/call active `llm.provider` plugins through the host broker |

The host enforces these on every call and shows them to the user on the consent card. Encode payloads with `encode_parts` and decode results with `decode_parts`. `ctx.host.call_blocking(ctx.invocation_id, HOST_CAP_MODEL, &payload)` handles polling and cancellation; lower-level `call_start` / `call_poll` / `call_cancel` calls are also available. `host.log(level, message)` writes to the host log.

The HTTP capability supports both `http://` and `https://`. The legacy forms `[method, url]` and `[method, url, body]` return the raw body on 2xx. The structured form `[method, url, headers, body]` (headers are newline-separated `Name: value` lines) returns `[status, headers, body]` for every response, including non-2xx errors, so provider plugins can extract native error envelopes.

`microproviders` is the sole chat-facing provider plugin (`chat.message`). It requests `PERM_HTTP`, `PERM_SECRETS`, and `PERM_PROVIDERS`. Provider plugins provide `CAP_LLM_PROVIDER` and use the shared provider protocol in `microchat-api`: `info` returns a manifest (id, display name, secret key name, default model), `build_request` turns normalized messages/model/conversation id into an HTTP request with a `{{api_key}}` placeholder in header values or URL, and `parse_response` turns the structured HTTP result into normalized content or an error. The common layer substitutes the stored secret, sets a `microchat/<version> (provider <id>)` User-Agent, performs retries/transport, and keeps per-session conversation history and stable session IDs. The host broker exposes `[list]` and `[call, identity, method, payload]` through `HOST_CAP_PROVIDER` only to plugins declaring `PERM_PROVIDERS`, and only reaches active plugins declaring `CAP_LLM_PROVIDER`.

Provider API keys are entered with `/key <name>` (hidden input in the TUI/interactive CLI) into `<data-dir>/secrets`; `/keys` opens a selectable list of provider keys with set/missing status (values are never shown). `/providers`, `/provider <id>`, `session` inheritance (`new <source session id>`), and `/model <id>` send control payloads to chat plugins via `METHOD_CHAT_CONTROL`, which `microproviders` handles per session. `microproviders` parses provider usage/finish metadata, starts concurrent provider requests for asynchronous `METHOD_CHAT_START` jobs, reports real request stages, and returns compact request stats (`ChatRequestStats`) with each completed reply.

## Loading and consent

The host watches the plugins directory and loads new or changed libraries automatically, without a restart. A new plugin file stays pending until the user approves it; approval is recorded by content hash, and disabled plugins stay off for that identity. State is stored in `<data-dir>/state.tsv`. The plain CLI and the TUI show an inline consent card with Accept, Deny, and later choices.

## Metadata limits

- `name`: up to 63 chars, `[A-Za-z0-9._-/]`
- `version`: up to 31 chars, `[A-Za-z0-9._+-]`
- `description`: up to 159 chars, single line
- ABI version defaults to `ABI_VERSION`; pass `abi_version: N` to override
