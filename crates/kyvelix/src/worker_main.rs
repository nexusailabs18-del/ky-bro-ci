use std::sync::Arc;
use anyhow::Result;
use tracing::info;

use kyvelix_core::browser::Browser;
use kyvelix_core::scheduler::Scheduler;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::tab::TabId;

/// Per-tab worker entry point (M1 skeleton).
///
/// TODO(M2+): once process-per-tab lands (deterministic_isolation flags),
/// this becomes the renderer worker main loop fed by IPC.
#[allow(unused_variables, dead_code)]
pub async fn worker_main(
    browser: Arc<dyn Browser>,
    scheduler: Arc<Scheduler>,
    event_bus: Arc<EventBus>,
    tab_id: TabId,
) -> Result<()> {
    info!("Worker process started for tab {:?} (skeleton)", tab_id);
    info!("Worker process exiting for tab {:?}", tab_id);
    Ok(())
}
