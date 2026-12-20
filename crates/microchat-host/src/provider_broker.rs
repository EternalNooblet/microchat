//! Host-mediated broker for `llm.provider` plugins. Only plugins with the
//! `providers.call` permission can list or invoke active provider plugins, and
//! only plugins that declared `llm.provider` are reachable.

use microchat_api::{
    ProviderHostEntry, CAP_LLM_PROVIDER, STATUS_CANCELLED, STATUS_NOT_FOUND,
    STATUS_PERMISSION_DENIED, STATUS_UNSUPPORTED,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::instance::PluginInstance;
use crate::runtime::RuntimeError;

pub trait ProviderBroker: Send + Sync {
    fn list(&self) -> Result<Vec<ProviderHostEntry>, RuntimeError>;
    fn call(
        &self,
        identity: &str,
        method: u32,
        payload: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, RuntimeError>;
}

#[derive(Default)]
pub struct ProviderRegistry {
    providers: Mutex<Vec<Weak<PluginInstance>>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&self, instances: Vec<&Arc<PluginInstance>>) {
        let mut providers = self.providers.lock().unwrap_or_else(|p| p.into_inner());
        providers.clear();
        for instance in instances {
            if instance.info.provided & CAP_LLM_PROVIDER != 0 {
                providers.push(Arc::downgrade(instance));
            }
        }
    }

    pub fn clear(&self) {
        self.providers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

impl ProviderBroker for ProviderRegistry {
    fn list(&self) -> Result<Vec<ProviderHostEntry>, RuntimeError> {
        let mut entries = Vec::new();
        let providers = self.providers.lock().unwrap_or_else(|p| p.into_inner());
        for weak in providers.iter() {
            let Some(instance) = weak.upgrade() else {
                continue;
            };
            if instance.info.provided & CAP_LLM_PROVIDER == 0 || !instance.is_accepting() {
                continue;
            }
            entries.push(ProviderHostEntry {
                identity: instance.info.identity.clone(),
                version: instance.info.version.clone(),
                description: instance.info.description.clone(),
            });
        }
        entries.sort_by(|a, b| a.identity.cmp(&b.identity));
        Ok(entries)
    }

    fn call(
        &self,
        identity: &str,
        method: u32,
        payload: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, RuntimeError> {
        if cancel.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        let target = {
            let providers = self.providers.lock().unwrap_or_else(|p| p.into_inner());
            providers
                .iter()
                .filter_map(Weak::upgrade)
                .find(|instance| instance.info.identity == identity)
        };
        let Some(instance) = target else {
            return Err(RuntimeError::NotFound(format!(
                "active provider plugin '{identity}' not found"
            )));
        };
        if instance.info.provided & CAP_LLM_PROVIDER == 0 {
            return Err(RuntimeError::PermissionDenied(format!(
                "plugin '{identity}' does not provide llm.provider"
            )));
        }
        let result = instance
            .invoke(CAP_LLM_PROVIDER, method, payload, 0, 0)
            .map_err(|error| match error.status {
                STATUS_CANCELLED => RuntimeError::Cancelled,
                STATUS_UNSUPPORTED => RuntimeError::Unsupported(error.message),
                STATUS_NOT_FOUND => RuntimeError::NotFound(error.message),
                STATUS_PERMISSION_DENIED => RuntimeError::PermissionDenied(error.message),
                _ => RuntimeError::Io(format!("provider call failed: {error}")),
            });
        if cancel.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        result
    }
}
