use laravel::model::{BelongsTo, HasMany, model};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::identifiers::uuid_ids;
use crate::operations::models::{Assignment, AssignmentId, Document};

use super::Intent;

uuid_ids!(pub(crate) InputId, RunId, SourceRowId, ObservationId);
uuid_ids!(pub(super) TransactionId);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub(crate) struct SourceId(pub(crate) String);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Component {
    Filesystem,
    External,
}

#[model(table = "inputs")]
pub(crate) struct Input {
    pub id: InputId,
    pub component: Component,
    pub root: Option<String>,
    #[has_many]
    pub runs: HasMany<DiscoveryRun>,
}

#[model(table = "discovery_runs")]
pub(crate) struct DiscoveryRun {
    pub id: RunId,
    pub input_id: InputId,
    pub assignment_id: AssignmentId,
    pub continuation: Option<String>,
    pub coverage: Option<Document>,
    pub batches: i32,
    pub intent: Intent,
    pub abandoned_at: Option<Timestamp>,
    #[belongs_to]
    pub input: BelongsTo<Input>,
    #[belongs_to]
    pub assignment: BelongsTo<Assignment>,
    #[has_many(foreign_key = "run_id")]
    pub observations: HasMany<DiscoveryItem>,
}

#[model(table = "discovery_items")]
pub(crate) struct DiscoveryItem {
    #[key]
    pub model_id: ObservationId,
    pub run_id: RunId,
    pub input_id: InputId,
    pub source_id: SourceId,
    pub observation: Document,
    pub first_observation: Option<Document>,
    pub expectation_observations: Option<Document>,
    #[belongs_to(foreign_key = "run_id")]
    pub run: BelongsTo<DiscoveryRun>,
}

#[model(table = "catalogue_sources")]
pub(crate) struct CatalogueSource {
    #[key]
    pub model_id: SourceRowId,
    pub input_id: InputId,
    pub source_id: SourceId,
    pub item_uri: String,
    #[belongs_to]
    pub input: BelongsTo<Input>,
}

#[model(table = "acquisitions")]
pub(super) struct AcquisitionRow {
    #[key]
    pub transaction_id: TransactionId,
    pub run_id: RunId,
    pub source_id: SourceId,
    pub assignment_id: AssignmentId,
    #[belongs_to(foreign_key = "run_id")]
    pub run: BelongsTo<DiscoveryRun>,
    #[belongs_to]
    pub assignment: BelongsTo<Assignment>,
}
