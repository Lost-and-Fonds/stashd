use std::fmt;

use laravel::db::{AnyRow, Decode, Json, Value};
use laravel::model::{BelongsTo, HasMany, model};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

use super::WorkKey;

macro_rules! identifiers {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, laravel::Newtype)]
        #[serde(transparent)]
        pub struct $name(pub(super) Uuid);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    )+};
}

identifiers!(AssignmentId, DemandId, AttemptId, WorkerId);

impl From<Uuid> for AssignmentId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

/// An opaque, department-owned persisted JSON envelope. The Operations
/// ledger must preserve exact JSON bytes, including number spelling.
pub(super) type Document = Json<Box<RawValue>>;

#[derive(Clone, Debug, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub(super) struct JobType(pub(super) String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "i16", try_from = "i16")]
pub enum Priority {
    Routine = 0,
    Interactive = 1,
}

impl Decode for Priority {
    fn decode(row: &AnyRow, index: usize) -> laravel::Result<Self> {
        Self::try_from(i16::decode(row, index)?)
    }
}

impl TryFrom<i16> for Priority {
    type Error = laravel::Error;

    fn try_from(value: i16) -> laravel::Result<Self> {
        match value {
            0 => Ok(Self::Routine),
            1 => Ok(Self::Interactive),
            _ => Err(laravel::Error::msg("Invalid saved Operations priority")),
        }
    }
}

impl From<Priority> for i16 {
    fn from(value: Priority) -> Self {
        value as Self
    }
}

impl<'a> From<Priority> for Value<'a> {
    fn from(value: Priority) -> Self {
        (value as i16).into()
    }
}

impl<'a> From<&Priority> for Value<'a> {
    fn from(value: &Priority) -> Self {
        (*value).into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Pause {
    Requested,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub(super) enum AttemptOutcome {
    Succeeded,
    Interrupted,
    Failed,
    Paused,
    Cancelled,
    Deferred,
    ProviderWait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailureKind {
    Permanent,
    Retryable,
}

#[model(table = "assignments")]
pub(super) struct Assignment {
    pub id: AssignmentId,
    pub job_type: JobType,
    pub work_key: WorkKey,
    pub priority: Priority,
    pub predecessor: Option<AssignmentId>,
    pub admitted_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub pause: Option<Pause>,
    pub cancel_requested_at: Option<Timestamp>,
    pub cancelled_at: Option<Timestamp>,
    pub observed_watermark: Option<i64>,
    pub follow_up: Option<Document>,
    #[belongs_to(foreign_key = "predecessor")]
    pub previous: BelongsTo<Option<Assignment>>,
    #[has_many]
    pub demands: HasMany<Demand>,
}

#[model(table = "demands")]
pub(super) struct Demand {
    pub id: DemandId,
    pub assignment_id: AssignmentId,
    pub observation: String,
    pub input: Document,
    pub available_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub result: Option<Document>,
    pub error: Option<String>,
    pub retry_failures: i32,
    pub cancelled_at: Option<Timestamp>,
    #[belongs_to]
    pub assignment: BelongsTo<Assignment>,
    #[has_many]
    pub attempts: HasMany<AttemptRecord>,
}

#[model(table = "attempts")]
pub(super) struct AttemptRecord {
    pub id: AttemptId,
    pub demand_id: DemandId,
    pub started_at: Timestamp,
    pub lease_until: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub outcome: Option<AttemptOutcome>,
    pub failure_kind: Option<FailureKind>,
    pub failure: Option<String>,
    pub worker_id: Option<WorkerId>,
    #[belongs_to]
    pub demand: BelongsTo<Demand>,
    #[belongs_to]
    pub worker: BelongsTo<Option<Worker>>,
}

#[model(table = "workers")]
pub(super) struct Worker {
    pub id: WorkerId,
    pub pid_namespace: String,
    pub pid: i32,
    pub start_ticks: i64,
    pub started_at: Timestamp,
    pub stopped_at: Option<Timestamp>,
    #[has_many]
    pub attempts: HasMany<AttemptRecord>,
}
