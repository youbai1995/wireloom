use agent_hub_core::proxy::{self, ProxyHandle};
use tokio::sync::Mutex;

/// Holds the currently running proxy so it can be restarted after provider changes.
pub struct AppState {
    proxy: Mutex<Option<ProxyHandle>>,
    provider_sync: Mutex<()>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            proxy: Mutex::new(None),
            provider_sync: Mutex::new(()),
        }
    }

    pub async fn lock_provider_sync(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.provider_sync.lock().await
    }

    pub async fn proxy_port(&self) -> Option<u16> {
        self.proxy.lock().await.as_ref().map(|handle| handle.port)
    }

    pub async fn restart_proxy(&self) -> anyhow::Result<u16> {
        let mut guard = self.proxy.lock().await;
        if let Some(handle) = guard.as_ref() {
            return Ok(handle.port);
        }
        let handle = proxy::run_proxy().await?;
        let port = handle.port;
        *guard = Some(handle);
        Ok(port)
    }
}
