# Microchat Rust AI Harness — Architecture Plan

Date: 2026-12-18
Status: Core architecture, plugin lifecycle, host runtime capabilities, session routing, the host-driven `ui.shell` protocol, the first real UI plugin (`microtui`), HTTPS/headers host HTTP, the host-mediated provider broker, `microproviders`, and the first two provider plugins (OpenCode Go and CommandCode GOAT) are implemented and verified. Remaining open work: complete initial feature list, tools, streaming providers, and richer provider catalog tooling.

## Goal

Build an ultra-lightweight, native-speed AI harness in Rust. Every user-facing feature is a plugin from the start.

## Fixed decisions

- **Rust only:** harness, plugin SDK, and plugins.
- **One visible OS process:** the harness. No VM, managed runtime, or worker processes.
- **In-process native plugins:** each plugin is one native shared library for the host platform/architecture, built as a Rust `cdylib` with its dependencies linked in.
- **Single plugin file:** no sidecar metadata or configuration files beside the plugin.
- **Native hot loading and unloading:** plugins load at runtime, accept work, drain, and unload without restarting the harness.
- **Minimal kernel:** only essential infrastructure lives in the host. Features remain plugins.
- **UI library:** `ratatui` 0.30.2 with only `std` and `layout-cache` enabled and `ratatui-crossterm`/`crossterm` 0.29 as the backend, giving built-in layout/widgets with the smallest practical dependency set for the default backend. (A Termion backend pulls fewer crates but is Unix-only and needs a custom input/resize/paste loop.)
- **No experimental runtime platform:** use stable Rust and straightforward native tooling.

Development environment: Linux x86_64. A plugin binary is built for its target OS and CPU.

## Accepted limitation

An in-process native plugin cannot be guaranteed never to crash or hang the harness.

The host provides panic containment at the ABI boundary, validation, cooperative cancellation, and safe unloading after all plugin work stops. A segmentation fault, abort, memory corruption, OOM, or permanently stuck native call can still kill or block the harness. Disable cannot unload while such code is active.

This limitation was explicitly accepted when choosing native in-process libraries over worker processes, WebAssembly, or virtual machines.

## Runtime architecture

### Harness kernel

The trusted host owns:

- plugin discovery, snapshots, validation, dynamic loading, draining, and unloading
- the host-owned plugin consent and management menu
- persisted plugin approval, denial, enabled, and disabled records
- capability registration and invocation policy
- event and message routing
- shared message, session, storage, and error types
- scheduling and cancellation
- host runtime access such as model calls, HTTP, filesystem, terminal, and secrets

### Plugin SDK boundary

- Plugins expose a small versioned C ABI via a Rust SDK.
- Rust ABI types, trait objects, and owned Rust values never cross the library boundary.
- Handles and buffers cross the boundary; the SDK wraps typed Rust operations.
- Every exported entry point is protected against unwinding panics.
- The host validates version compatibility, handles, lengths, and buffers.
- Each feature implements capabilities through host-defined interfaces. Plugins do not call other plugins directly.

### Why the menu is in the kernel

The host-owned consent menu and plugin manager cannot be plugins. Otherwise an untrusted plugin could approve or load itself or other plugins. Normal chat UI, providers, tools, and other features remain plugins.

## Plugin lifecycle

### Adding a plugin

1. The host detects a new native library in the plugins directory via startup/manual scans and a background directory watcher.
2. It waits until the file is complete and stable, reads the bytes into a snapshot, and computes a content hash.
3. It reads embedded plugin metadata and declared capabilities without executing plugin code.
4. The host shows name, version, requested capabilities, and hash in its consent menu, with **Accept** and **Deny** actions.
5. Nothing from the plugin executes before acceptance.

The plugin file embeds its identity, version, and capability declaration. Approval is tied to the exact content hash.

### Approval and denial

- **Accept:** the host records approval for that exact content hash and loads the plugin.
- **Deny:** the plugin does not execute. The denial is remembered for that exact content hash across restarts. A changed file is a new decision. A denied file can later be accepted through the menu.
- **Updated file:** a different hash requires a new decision even when plugin identity is unchanged.
- If an updated version is denied, any previously approved loaded version stays running.
- If an updated version is accepted, a new instance starts and receives new work. The old instance drains in-flight work and unloads.

### Running plugins

- An enabled plugin is loaded in the harness process.
- The host routes work to each enabled plugin instance through its registered capabilities.
- All host entry points are tracked so the host knows when the library is idle.
- The host retains the library image in memory. Deleting or replacing the source file does not unload or alter the active instance.
- The menu can report that an active plugin's source file is missing.

### Disabling and deleting

- **Disable:** stop routing new work, cancel or drain current work, unload the library once no plugin code is active, and persist disabled state.
- **Disable + delete:** perform Disable first, then delete the source file.
- If deletion fails, the plugin remains disabled and unloaded; the menu reports the failure.
- If the file is already missing, Disable just unloads the plugin.
- Before deleting, the host verifies the file still contains the version being disabled. If it has been replaced by a pending newer version, do not delete that new file; disable the old plugin and leave the new file for its own decision.
- Re-adding a deleted or changed file does not auto-start it. It remains disabled until enabled through the menu; unapproved content still needs consent.
- Host filesystem events caused by host-initiated deletion are ignored.

All approval/denial decisions and enabled/disabled state are stored in host data (`state.tsv`), keeping plugins single-file.

## Planned repository shape

- **Host binary:** composition root and minimal trusted kernel.
- **Plugin API crate:** versioned ABI, shared FFI-safe data types, capability contracts.
- **Plugin SDK crate:** safe Rust wrappers for authoring plugins.
- **Plugin crates:** feature implementations built as native libraries into the plugins directory.
- **Sample plugin and test fixtures:** prove loading, consent, unloading, update, deletion, panic, and built-in validation paths.

Workspace crate names, dependency choices, standard-library threading/loader approach, and ABI v1 are fixed in the current implementation (see README).

## Open items

1. **Open:** Collect the complete initial feature list (two sample chat plugins and the `microtui` UI plugin exist).
2. **Baseline done:** Group features by capability type and identify shared kernel primitives (capability/permission bitmasks in `microchat-api`; `ui.shell` capability and snapshot/action protocol).
3. **Baseline done:** Define the smallest capability contracts and message/session data model (`chat.message`, `ui.shell`, permission-gated host capabilities, shared `Message`/`Session` types, host session routing).
4. **Done:** Define the C ABI and plugin metadata format (ABI v1 and embedded metadata record).
5. **Done:** Decide how asynchronous host capabilities and cancellation cross the boundary safely (handle-based start/poll/cancel with cooperative cancellation).
6. **Done:** Choose concrete dependencies and workspace layout (standard-library-first workspace plus slim Ratatui/Crossterm dependencies for the `microtui` plugin).
7. **Done:** Implement and verify the plugin lifecycle and consent rules before feature plugins (verified by lifecycle tests).

## Ruled out

- WebAssembly
- virtual machines, microVMs, and hypervisor sandboxes
- separate worker processes for plugins
- managed or scripting plugin languages
- non-Rust plugin languages
- relying on an experimental pre-1.0 runtime platform
