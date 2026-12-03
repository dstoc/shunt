//! The supported workflow shapes and state-entry version rule.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkflowStateId(Cow<'static, str>);

impl From<String> for WorkflowStateId {
    fn from(value: String) -> Self {
        Self(Cow::Owned(value))
    }
}

pub const WORKFLOW_REVISION: u32 = 2;

impl WorkflowStateId {
    pub const IMPLEMENT: Self = Self(Cow::Borrowed("implement"));
    pub const DONE: Self = Self(Cow::Borrowed("done"));

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Activate,
    Complete,
    SubmitForReview,
    Accept,
    Reopen,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Self::Activate => "activate",
            Self::Complete => "complete",
            Self::SubmitForReview => "submit_for_review",
            Self::Accept => "accept",
            Self::Reopen => "reopen",
        }
    }
    pub fn destination_kind(self) -> &'static str {
        match self {
            Self::Activate => "work",
            Self::Complete | Self::Accept => "terminal",
            Self::SubmitForReview => "review",
            Self::Reopen => "work",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Actor {
    External,
    Run,
    Reviewer,
    Owner,
}

pub fn available_actions(
    revision: u32,
    kind: &str,
    actor: Actor,
    review: bool,
) -> &'static [Action] {
    match (kind, actor) {
        ("work", Actor::Run) if review => &[Action::SubmitForReview],
        ("review", Actor::Reviewer) if review => &[Action::Accept],
        ("terminal", Actor::Owner) if review => &[Action::Reopen],
        ("external_wait", Actor::External) if revision > WORKFLOW_REVISION => &[Action::Activate],
        ("work", Actor::Run) => &[Action::Complete],
        ("work", Actor::External) if revision == WORKFLOW_REVISION => &[Action::Complete],
        _ => &[],
    }
}

/// A pinned activation path can opt into a fixed review loop.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub revision: u32,
    pub initial_external_wait: String,
    pub activate: Activation,
    pub complete: Completion,
    pub review: Option<Review>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activation {
    pub actor: ExternalTracer,
    pub to_work: String,
}
#[derive(Deserialize)]
pub enum ExternalTracer {
    #[serde(rename = "external:tracer")]
    Tracer,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub to_terminal: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub state: String,
    #[serde(rename = "reviewer")]
    _reviewer: ReviewActor,
    pub evidence: EvidenceRequirement,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRequirement {
    pub kind: EvidenceKind,
    pub name: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    File,
    Folder,
}
impl EvidenceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
        }
    }
}

#[derive(Deserialize)]
pub enum ReviewActor {
    #[serde(rename = "external:reviewer")]
    Reviewer,
}

impl Definition {
    pub fn states(&self) -> impl Iterator<Item = (&str, &str)> {
        [
            ("external_wait", self.initial_external_wait.as_str()),
            ("work", self.activate.to_work.as_str()),
            ("terminal", self.complete.to_terminal.as_str()),
        ]
        .into_iter()
        .chain(
            self.review
                .iter()
                .map(|review| ("review", review.state.as_str())),
        )
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.revision > WORKFLOW_REVISION,
            "revision must exceed the built-in revision"
        );
        if let Some(name) = self
            .review
            .as_ref()
            .map(|review| review.evidence.name.as_str())
        {
            anyhow::ensure!(valid_artifact_name(name), "invalid Review evidence name");
        }
        let mut seen = std::collections::BTreeSet::new();
        for (_, id) in self.states() {
            anyhow::ensure!(
                !id.is_empty()
                    && id.len() <= 64
                    && id.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'-' | b'_')),
                "invalid workflow state ID"
            );
            anyhow::ensure!(seen.insert(id), "state IDs must be distinct");
        }
        Ok(())
    }
}

pub fn valid_artifact_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

/// The entry version stays fixed for the duration of this visit to the state.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StateEntry {
    #[serde(rename = "workflow_state")]
    pub state: WorkflowStateId,
    #[serde(rename = "state_entry_version")]
    pub entry_version: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransitionError {
    StaleVersion,
    ActionUnavailable,
    VersionExhausted,
}

impl StateEntry {
    /// Decide the next entry using the issue version read in the write transaction.
    pub fn transition(
        &self,
        destination: Option<WorkflowStateId>,
        issue_version: i64,
        base_version: i64,
    ) -> Result<Self, TransitionError> {
        if base_version != issue_version {
            return Err(TransitionError::StaleVersion);
        }
        let state = destination.ok_or(TransitionError::ActionUnavailable)?;
        let entry_version = issue_version
            .checked_add(1)
            .ok_or(TransitionError::VersionExhausted)?;
        Ok(Self {
            state,
            entry_version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INITIAL: StateEntry = StateEntry {
        state: WorkflowStateId::IMPLEMENT,
        entry_version: 1,
    };

    #[test]
    fn complete_uses_the_issue_version_observed_by_the_actor() {
        // Assignment and start advanced the issue version during the same state entry.
        assert_eq!(
            available_actions(WORKFLOW_REVISION, "work", Actor::External, false),
            &[Action::Complete]
        );
        assert_eq!(
            INITIAL.transition(Some(WorkflowStateId::DONE), 3, 1),
            Err(TransitionError::StaleVersion)
        );
        let next = INITIAL
            .transition(Some(WorkflowStateId::DONE), 3, 3)
            .unwrap();
        assert_eq!(next.state, WorkflowStateId::DONE);
        assert_eq!(next.entry_version, 4);
        assert_eq!(INITIAL.entry_version, 1);
    }

    #[test]
    fn a_lost_transition_response_cannot_create_a_second_entry() {
        let done = INITIAL
            .transition(Some(WorkflowStateId::DONE), 1, 1)
            .unwrap();
        assert!(available_actions(WORKFLOW_REVISION, "terminal", Actor::Run, false).is_empty());
        assert_eq!(
            done.transition(None, 2, 1),
            Err(TransitionError::StaleVersion)
        );
        assert_eq!(
            done.transition(None, 2, 2),
            Err(TransitionError::ActionUnavailable)
        );
    }

    #[test]
    fn an_exhausted_sqlite_version_cannot_wrap_to_an_older_entry() {
        assert_eq!(
            INITIAL.transition(Some(WorkflowStateId::DONE), i64::MAX, i64::MAX),
            Err(TransitionError::VersionExhausted)
        );
    }
}
