use std::sync::Arc;
use async_trait::async_trait;
use thiserror::Error;
use tracing::info;
use url::Url;

use crate::frame::Frame;
use crate::scheduler::Scheduler;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NavigationState {
    Initiate,
    DnsLookup,
    Connecting,
    TlsHandshake,
    RequestSent,
    ResponseReceived,
    Processing,
    DomContentLoaded,
    LoadComplete,
    Failed,
}

#[derive(Debug, Error)]
pub enum NavError {
    #[error("Network error: {0}")]
    NetworkError(String),
    #[error("Navigation aborted: {0}")]
    Aborted(String),
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),
    #[error("Timeout")]
    Timeout,
    #[error("Internal error: {0}")]
    Internal(String),
}

pub type NavFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NavError>> + Send>>;

#[async_trait]
pub trait Navigation: Send + Sync {
    async fn navigate(&self, url: Url, opts: crate::tab::NavOpts) -> Result<(), NavError>;
    async fn reload(&self, ignore_cache: bool) -> Result<(), NavError>;
    fn stop(&self);
    fn state(&self) -> NavigationState;
}

pub struct NavigationImpl {
    frame: Arc<dyn Frame>,
    // TODO(M3+): wired when navigation scheduling lands
    #[allow(dead_code)]
    scheduler: Arc<Scheduler>,
    state: std::sync::atomic::AtomicU8,
}

impl NavigationImpl {
    pub fn new(
        frame: Arc<dyn Frame>,
        scheduler: Arc<Scheduler>,
    ) -> Self {
        Self {
            frame,
            scheduler,
            state: std::sync::atomic::AtomicU8::new(NavigationState::Initiate as u8),
        }
    }
}

#[async_trait]
impl Navigation for NavigationImpl {
    async fn navigate(&self, url: Url, _opts: crate::tab::NavOpts) -> Result<(), NavError> {
        self.state.store(NavigationState::Initiate as u8, std::sync::atomic::Ordering::SeqCst);
        info!("Navigation started to {}", url);

        self.state.store(NavigationState::DnsLookup as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::Connecting as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::TlsHandshake as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::RequestSent as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::ResponseReceived as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::Processing as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::DomContentLoaded as u8, std::sync::atomic::Ordering::SeqCst);
        self.state.store(NavigationState::LoadComplete as u8, std::sync::atomic::Ordering::SeqCst);

        info!("Navigation completed to {}", url);
        Ok(())
    }

    async fn reload(&self, _ignore_cache: bool) -> Result<(), NavError> {
        let url = self.frame.url();
        self.navigate(url, crate::tab::NavOpts::default()).await
    }

    fn stop(&self) {
        self.state.store(NavigationState::Failed as u8, std::sync::atomic::Ordering::SeqCst);
    }

    fn state(&self) -> NavigationState {
        match self.state.load(std::sync::atomic::Ordering::SeqCst) {
            0 => NavigationState::Initiate,
            1 => NavigationState::DnsLookup,
            2 => NavigationState::Connecting,
            3 => NavigationState::TlsHandshake,
            4 => NavigationState::RequestSent,
            5 => NavigationState::ResponseReceived,
            6 => NavigationState::Processing,
            7 => NavigationState::DomContentLoaded,
            8 => NavigationState::LoadComplete,
            _ => NavigationState::Failed,
        }
    }
}