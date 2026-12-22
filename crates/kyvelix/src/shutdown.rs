use std::sync::Arc;
use std::time::Duration;
use anyhow::Result;
use tokio::time::timeout;
use tracing::{info, warn, error};

use kyvelix_core::browser::Browser;

pub struct ShutdownHandle {
    browser: Arc<dyn Browser>,
}

impl ShutdownHandle {
    pub fn new(browser: Arc<dyn Browser>) -> Self {
        Self { browser }
    }

    pub async fn wait_for_signal(&mut self) {
        let _ = tokio::signal::ctrl_c().await;
    }

    pub async fn initiate(self) -> Result<()> {
        info!("Initiating graceful shutdown");

        let drain_future = self.browser.close();
        match timeout(Duration::from_secs(30), drain_future).await {
            Ok(Ok(())) => info!("Browser shutdown complete"),
            Ok(Err(e)) => error!("Browser shutdown error: {}", e),
            Err(_) => warn!("Browser shutdown timed out after 30s, forcing exit"),
        }

        info!("Shutdown complete");
        Ok(())
    }
}