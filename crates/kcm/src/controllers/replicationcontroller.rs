//! ReplicationControllers are driven by the ReplicaSet controller, as upstream wraps it.

use super::{replicaset, Ctx};
use replicaset::types::ReplicationController;

pub const NAME: &str = "replicationcontroller-controller";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    replicaset::run_kind::<ReplicationController>(ctx, NAME).await
}
