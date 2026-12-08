//! The JSON contracts shared by the CLI, assignment stream, and executor.

use std::{collections::BTreeSet, path::PathBuf};

use crate::workflow::{StateEntry, WorkflowStateId};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const FIXED_CHOICE: crate::routing::ModelEffort<'static> = crate::routing::ModelEffort {
    model: "local-command",
    effort: "fixed",
};
pub const LOG_LIMIT: usize = 64 * 1024;
pub const USAGE_LIMIT: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct Policy {
    #[ts(type = "number")]
    pub revision: i64,
    pub source: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplacePolicy {
    pub base_revision: i64,
    pub source: String,
}

/// Maximum UTF-8 bytes in an issue description.
pub const ISSUE_DESCRIPTION_LIMIT: usize = 8192;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateIssue<T: Ord = Uuid> {
    pub request_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<Uuid>,
    pub title: String,
    pub description: Option<String>,
    #[serde(default)]
    pub blocked_by: BTreeSet<T>,
    #[serde(default)]
    pub blocks: BTreeSet<T>,
    pub duplicate_of: Option<T>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangeDuplicate<T = Uuid> {
    Add { target: T },
    Move { from: T, to: T },
    Remove { target: T },
}

impl<T> ChangeDuplicate<T> {
    pub fn try_map<U, E>(
        self,
        mut resolve: impl FnMut(T) -> Result<U, E>,
    ) -> Result<ChangeDuplicate<U>, E> {
        Ok(match self {
            Self::Add { target } => ChangeDuplicate::Add {
                target: resolve(target)?,
            },
            Self::Move { from, to } => ChangeDuplicate::Move {
                from: resolve(from)?,
                to: resolve(to)?,
            },
            Self::Remove { target } => ChangeDuplicate::Remove {
                target: resolve(target)?,
            },
        })
    }
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct Created {
    pub issue_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposeIssue {
    pub execution_id: Uuid,
    pub request_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    #[serde(default)]
    pub blocked_by: BTreeSet<String>,
    #[serde(default)]
    pub blocks: BTreeSet<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approve,
    Reject,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub base_version: i64,
    pub decision: ReviewDecision,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmHandoff {
    pub execution_id: Uuid,
    pub base_version: i64,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct HandoffBlocker {
    pub issue_id: String,
    pub canonical_issue_id: String,
}

#[derive(Serialize, ts_rs::TS)]
pub struct Handoff {
    pub base_version: i64,
    pub blockers: Vec<HandoffBlocker>,
}

#[derive(Serialize, ts_rs::TS)]
pub struct AgentHandoff {
    #[serde(flatten)]
    pub proof: Handoff,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable, type = "true")]
    pub has_hidden_blocker: bool,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub run_id: Uuid,
    pub run_key: String,
    pub model: String,
    pub effort: String,
    /// Frozen profile identity selected by the server.
    pub profile: String,
    /// Canonical instance/project reference.
    pub project: String,
    /// Names from the frozen workflow definition, not UUIDs.
    pub workflow: String,
    pub state: String,
}

#[derive(Clone, Serialize, Deserialize, ts_rs::TS)]
pub struct Repository {
    pub path: PathBuf,
    pub revision: String,
    pub commit: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakeAction {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_versions: Vec<Uuid>,
    pub base_version: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakeClaimAction {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_versions: Vec<Uuid>,
    pub base_version: i64,
    pub workflow_revision: u32,
}

/// Conflict detail shared by the server and the CLI's bounded allowlist.
pub const STALE_ISSUE_MOVE: &str =
    "stale issue version; refresh the observed issue version before retrying";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectMove {
    pub state: Uuid,
    pub base_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleAction {
    pub base_version: i64,
    pub workflow_revision: u32,
    #[serde(default)]
    pub evidence_versions: Vec<Uuid>,
}

#[derive(Serialize, ts_rs::TS)]
pub struct ExternalWorkflow {
    #[serde(flatten)]
    pub view: WorkflowView,
    pub route_decision: Option<Uuid>,
}

#[derive(Serialize, ts_rs::TS)]
pub struct QualifiedActorWorkflow {
    #[serde(flatten)]
    pub workflow: ExternalWorkflow,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub pull_requests: Vec<PullRequestEvidence>,
}

#[derive(Serialize, ts_rs::TS)]
pub struct PullRequestEvidence {
    pub version_id: Uuid,
    pub url: String,
}

#[derive(Serialize, ts_rs::TS)]
pub struct WorkflowView {
    pub issue_id: Uuid,
    pub version: i64,
    pub workflow_revision: u32,
    #[serde(flatten)]
    pub entry: WorkflowEntry,
    pub available_actions: Vec<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional = nullable)]
    pub artifact_gates: std::collections::BTreeMap<String, Vec<crate::artifact_gate::GateCheck>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub effective_blockers: Vec<HandoffBlocker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub status: Option<String>,
}

/// Flatten the real entry when present, or omit the entire pair.
#[derive(Serialize, ts_rs::TS)]
#[serde(untagged)]
pub enum WorkflowEntry {
    Present(StateEntry),
    // Use StateEntry's wire names to exclude either field from the absent shape.
    #[ts(type = "{ [K in keyof StateEntry]?: never }")]
    Absent {},
}

impl WorkflowEntry {
    pub fn as_ref(&self) -> Option<&StateEntry> {
        match self {
            Self::Present(entry) => Some(entry),
            Self::Absent {} => None,
        }
    }

    pub fn into_option(self) -> Option<StateEntry> {
        match self {
            Self::Present(entry) => Some(entry),
            Self::Absent {} => None,
        }
    }
}

#[derive(Serialize, ts_rs::TS)]
pub struct ClaimWorkflow {
    #[serde(flatten)]
    pub view: WorkflowView,
    pub has_effective_blocker: bool,
    pub task: String,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct PromptVersion {
    pub item: Uuid,
    pub revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditPrompt {
    pub workflow_revision: Option<u32>,
    pub base_revision: i64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub state: Option<WorkflowStateId>,
    pub name: String,
    /// A null body retires the item. Require callers to send the field explicitly.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub body: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalAppend {
    pub execution_id: Uuid,
    pub request_id: Uuid,
    pub body: String,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct Launch {
    /// Scoped prompt revisions in the order used to build guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prompt_versions: Option<Vec<PromptVersion>>,
    /// Journal bodies through this revision are available on the run journal route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub journal_revision: Option<i64>,
    pub issue_id: Uuid,
    pub task: String,
    pub repository: Repository,
    pub workflow_state: WorkflowStateId,
    pub state_entry_version: i64,
    pub workflow_revision: u32,
    /// Older fixed assignments predate policy revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub policy_revision: Option<i64>,
    pub guidance: String,
    pub model: String,
    pub effort: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    // Each executor invocation keeps this identity across transport retries.
    pub execution_id: Uuid,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Wire envelope for writes made by an admitted executor. Only the report is persisted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReport<T> {
    pub execution_id: Uuid,
    pub report: T,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct LogChunk {
    pub sequence: u32,
    pub stream: OutputStream,
    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct CheckoutRevision {
    pub checkout_dir: String,
    pub commit: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProcessResult {
    Exited {
        code: i32,
        checkouts: Vec<CheckoutRevision>,
    },
    Interrupted {
        checkouts: Vec<CheckoutRevision>,
    },
    LaunchFailed {
        error: String,
        checkouts: Vec<CheckoutRevision>,
    },
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Finish {
    pub process: ProcessResult,
    pub usage: Option<Value>,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct Receipt {
    pub run_id: Uuid,
    pub process: ProcessResult,
    pub outcome: String,
    pub usage: Option<Usage>,
}

#[derive(Serialize, Deserialize, ts_rs::TS)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub requested_model: String,
    pub requested_effort: String,
    pub reported_model: Option<String>,
    pub reported_effort: Option<String>,
    pub effort_applied: Option<bool>,
    pub reporter: String,
    pub scope: Option<String>,
    pub raw: Value,
}

impl Usage {
    pub fn from_report(raw: Value, launch: &Launch) -> Self {
        Self::from_model_effort(raw, &launch.model, &launch.effort)
    }

    pub fn from_model_effort(raw: Value, model: &str, effort: &str) -> Self {
        let counter = |field: &str| raw.get(field).and_then(Value::as_u64);
        let string = |field: &str| raw.get(field).and_then(Value::as_str).map(String::from);
        Self {
            input_tokens: counter("input_tokens"),
            output_tokens: counter("output_tokens"),
            cache_read_tokens: counter("cache_read_tokens"),
            cache_write_tokens: counter("cache_write_tokens"),
            reported_model: string("model"),
            reported_effort: string("effort"),
            effort_applied: raw.get("effort_applied").and_then(Value::as_bool),
            scope: string("scope"),
            requested_model: model.into(),
            requested_effort: effort.into(),
            reporter: "executor".into(),
            raw,
        }
    }
}

/// Runner-authenticated observations bind local evidence to one admitted attempt.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    Live,
    Exited,
    Stopped,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipReport {
    pub execution_id: Uuid,
    pub observation: Ownership,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Directive {
    Continue,
    AwaitAdmission,
    Stop,
}

/// Metadata recorded by the instance for one change to the requested issue.
#[derive(Serialize, ts_rs::TS)]
pub struct IssueActivity {
    pub sequence: i64,
    pub timestamp: i64,
    pub kind: String,
    pub membership: crate::activity::Membership,
    pub issue_id: Uuid,
    pub actor: String,
    pub run_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub claim_id: Option<Uuid>,
    pub workflow_state: Option<WorkflowStateId>,
    pub issue_version: Option<i64>,
    pub action: Option<String>,
    pub from_state: Option<WorkflowStateId>,
    pub from_entry_version: Option<i64>,
    pub workflow_revision: Option<i64>,
}
