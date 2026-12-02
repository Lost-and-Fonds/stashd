mod discovery;
mod packages;
mod rpc;
mod staging;

pub(crate) use discovery::{DiscoveryBatch, DiscoveryProgress, MAX_DISCOVERIES};
pub(crate) use packages::Packages;
pub(crate) use rpc::{CommitDiscovery, InputMethod, invoke, invoke_acquire, run_input};
