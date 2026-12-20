//! Microchat host kernel: plugin lifecycle, consent state, capability
//! registration/invocation policy, routing, and host runtime access.

pub mod instance;
pub mod loader;
pub mod manager;
pub mod provider_broker;
pub mod runtime;
pub mod sha256;
pub mod shell;
pub mod state;

pub use instance::{HostEvent, InstanceInfo, InvokeError, LogEntry, PluginInstance};
pub use manager::{
    ActivePluginView, ConsentStatus, DeleteOutcome, FsEvent, InvalidPluginFile, Manager,
    ManagerConfig, ManagerError, ManagerWatcher, PluginFileView, ProviderKeyInfo, RouteResult,
    SourceStatus, HOST_ABI_VERSION,
};
pub use provider_broker::{ProviderBroker, ProviderRegistry};
pub use runtime::{DefaultHostRuntime, HostRuntime, RuntimeError, RuntimeRequest};
