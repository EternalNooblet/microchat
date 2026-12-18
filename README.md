# Microchat — Native Rust AI Harness

An ultra-lightweight, native-speed AI harness in Rust. The host binary is the
only OS process; every user-facing feature is an in-process native plugin
(`cdylib`) loaded and unloaded with `dlopen`/`dlclose`.

This repository implements the architecture in
[`microchat-rust-ai-harness.md`](microchat-rust-ai-harness.md).

## Workspace layout

| Path | Purpose |
| --- | --- |
| `crates/microchat-api` | Versioned C ABI, FFI-safe types, embedded metadata format, capability/permission constants, shared message/session/storage/error types |
| `crates/microchat-sdk` | Safe Rust wrappers and `export_plugin!` macro for authoring plugins |
| `crates/microchat-host` | Host kernel library (`microchat_host`) and `microchat` binary |
| `plugins/echo-chat` | Sample `chat.message` plugin that echoes input |
| `plugins/assistant-chat` | Sample `chat.message` plugin that calls the host model capability |
| `fixtures/*` | Test fixture plugins for consent, update, panic, permission, and validation paths |

No external crates are used. SHA-256, state persistence, the loader bindings,
and the runtime are implemented directly on stable Rust and `dlopen`.

## Initial feature list (open item 1)

Kernel features (trusted host, not plugins):

- Plugin discovery, stable snapshotting, SHA-256 content hash, embedded
  metadata validation, dynamic loading/unloading
- Host-owned consent and management menu (the `microchat` binary)
- Persisted approval/denial by exact content hash and persisted disabled state
  by plugin identity
- Capability registration and routing, permission enforcement at host calls
- Asynchronous host runtime calls with cooperative cancellation
- Shared message, session, storage, and error types

Feature plugins in this tree (capability `chat.message`):

- `microchat.echo-chat`: replies to chat messages
- `microchat.assistant-chat`: calls the host model runtime (requests
  `model.call` permission)

Capability contracts are intentionally small and versioned by
`ABI_VERSION = 1`.

## Plugin API and ABI (open items 3–6)

### Embedded metadata

Every plugin embeds a fixed-size `PluginMetadataRecord` (288 bytes) in a
read-only `.microchat.meta` section. The record starts with magic `MCHATPL1`
and contains:

- ABI version (`1`), metadata format version (`1`)
- Provided capability bitset and requested host permission bitset
- Name (≤ 63 bytes), version (≤ 31 bytes), description (≤ 159 bytes)

The host reads metadata from the snapshot bytes and validates ELF type/arch
(or Mach-O/PE per target), magic, format version, ABI version, known capability
and permission bits, and field validity **without loading or executing the
plugin**. Nothing runs before the user accepts the exact content hash.

### Capabilities and permissions

Provided capability bits (`provided` in metadata):

- `CAP_CHAT_MESSAGE` (`chat.message`)

Requested host permissions (`requested` in metadata, shown in consent menu and
enforced on every host call):

- `PERM_MODEL` (`model.call`)
- `PERM_HTTP` (`http.request`)
- `PERM_FILESYSTEM` (`filesystem.access`)
- `PERM_TERMINAL` (`terminal.exec`)
- `PERM_SECRETS` (`secrets.read`)
- `PERM_STORAGE` (`storage.kv`)

Chat contract: capability `CAP_CHAT_MESSAGE`, method `METHOD_CHAT_SEND = 1`,
input UTF-8 user message bytes, output UTF-8 reply bytes.

Host runtime capability codes are passed to the handle-based host call API:
`HOST_CAP_MODEL`, `HOST_CAP_HTTP`, `HOST_CAP_FILESYSTEM`, `HOST_CAP_TERMINAL`,
`HOST_CAP_SECRETS`, `HOST_CAP_STORAGE`. Payloads are part-encoded
(`[u32 LE len][bytes]...`, helpers `encode_parts`/`decode_parts`). Payloads and
responses have size limits; handles and buffers are validated by the host.

### Exported entry points

Every plugin exports four C ABI symbols:

- `microchat_plugin_create(host, config_ptr, config_len, out_instance)`
- `microchat_plugin_invoke(instance, request, out_response)`
- `microchat_plugin_destroy(instance, host)`
- `microchat_plugin_free_buffer(ptr, len, cap)`

Rust ABI types, trait objects, and owned Rust values never cross the boundary.
Only handles and plain buffers do. `export_plugin!` wraps every entry point in
`catch_unwind`, so a plugin panic becomes `STATUS_PANIC` instead of unwinding
across the boundary.

### Async host calls and cooperative cancellation (open item 5)

Within an invocation, the plugin receives a host API table and an
`invocation_id`. Host capabilities are asynchronous:

1. `call_start(capability, payload) -> handle` validates permissions,
   payload bounds, and inserts a tracked host request.
2. The host runs the capability on an in-process host thread, checking a
   cooperative cancel flag before and after runtime work.
3. `call_poll(handle)` returns pending, success bytes, or an error message.
   Host-owned buffers are freed through `host_free_buffer`.
4. `call_cancel(handle)` sets the request's cancel flag.
5. `is_cancelled(invocation_id)` lets plugin code observe cancellation of its
   own host invocation. `Host::call_blocking` polls while honoring it.

The host serializes entry-point calls per instance, tracks in-flight calls, and
only unloads (`dlclose`) after draining reaches zero active entry points.

## Plugin lifecycle behavior

- **Discovery/consent:** host scans the plugins directory, waits for file
  size/mtime stability across checks, snapshots bytes, hashes with SHA-256,
  parses/validates embedded metadata, and shows identity, version, requested
  capabilities, and hash in the menu with Accept/Deny.
- **Accept:** persists approval for that exact hash and loads if enabled.
- **Deny:** persists denial for that exact hash across restarts; no execution.
  A denied hash can be accepted later through the menu.
- **Changed file:** different hash always requires a new decision. If the new
  version is denied, the previously approved loaded version keeps running.
- **Accepted update:** the new instance loads and starts receiving work first;
  the old instance stops accepting work, drains in-flight calls gracefully, is
  destroyed, and its library image is unloaded.
- **Disable:** persists disabled identity, stops routing, cancels in-flight
  work cooperatively, drains, destroys, and unloads. Source file changes do not
  affect the loaded image; the menu reports a missing or replaced source.
- **Disable + delete:** disables/unloads first, then deletes only if the file
  still has the disabled version's exact hash. A replaced pending newer file is
  left in place for its own decision. Delete failures are reported while the
  plugin remains disabled and unloaded. Re-adding a file stays disabled until
  enabled; unapproved content still requires consent. Host-initiated deletions
  do not emit plugin filesystem events.
- **Persistence:** approvals, denials, and disabled identities live in
  `data_dir/state.tsv`; plugins stay single-file.

Host runtime defaults: deterministic local stub model, plain-HTTP client,
per-plugin sandboxed filesystem and storage under the data directory, secrets
from `data_dir/secrets` or `MICROCHAT_SECRET_*`, and permission-gated shell
terminal execution. `HostRuntime` is a trait so tests or the host binary can
inject another model/provider implementation.

## Build, test, and run

```sh
cargo build --workspace
cargo test --workspace
```

Run the host with the sample plugins:

```sh
mkdir -p plugins-copy
cp target/debug/libmicrochat_echo_chat.so plugins-copy/
cp target/debug/libmicrochat_assistant_chat.so plugins-copy/
cargo run -p microchat-host --bin microchat -- --plugins-dir plugins-copy --data-dir microchat-data
```

The menu has the host-owned plugin consent/manager screens, generic chat
routing to enabled chat plugins, rescan, and host log viewing. Approve plugins
in the plugin manager before using Chat.

Integration tests in `crates/microchat-host/tests/lifecycle.rs` prove loading,
consent, denial persistence, metadata validation without execution, permission
enforcement, async host calls, accepted update drain/unload, cancel-on-disable,
disable/delete rules including missing/replaced files and delete failure,
panic containment in init and invoke, and single-file plugin layout. If fixture
libraries are not already built, the tests build them into
`target/test-fixture-build` automatically.

## Accepted limitation

An in-process native plugin cannot be guaranteed never to crash or hang the
harness. The host contains Rust panics at the ABI boundary, validates handles,
lengths, and buffers, cancels cooperatively, and only unloads after all plugin
work stops. Segmentation faults, aborts, memory corruption, OOM, or permanently
stuck native calls can still kill or block the harness, as documented in the
architecture plan.
