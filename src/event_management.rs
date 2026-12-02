use laravel::event::{Event, listener};
use serde::Deserialize;

/// Transient observation of a committed continuation. Contains no provider state.
pub struct DiscoveryCheckpointCommitted {
    pub run_id: String,
    pub checkpoint: i32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryCoverage {
    Exhaustive,
    Partial,
    Indeterminate,
}

/// Unclassified fact about the Run's accepted coverage, independent of acquisition.
pub struct DiscoveryRunCompleted {
    pub run_id: String,
    pub coverage: DiscoveryCoverage,
}

#[listener]
async fn observe_discovery_checkpoint(event: Event<DiscoveryCheckpointCommitted>) {
    tracing::debug!(run_id = %event.run_id, checkpoint = event.checkpoint, "DiscoveryCheckpointCommitted");
}

#[listener]
async fn observe_discovery_completion(event: Event<DiscoveryRunCompleted>) {
    tracing::debug!(run_id = %event.run_id, coverage = ?event.coverage, "DiscoveryRunCompleted");
}
