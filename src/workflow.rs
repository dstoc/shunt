//! Workflow state identifiers and the state-entry version rule.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(transparent)]
pub struct WorkflowStateId(Cow<'static, str>);

impl From<String> for WorkflowStateId {
    fn from(value: String) -> Self {
        Self(Cow::Owned(value))
    }
}

pub const WORKFLOW_REVISION: u32 = 2;

impl WorkflowStateId {
    pub const IMPLEMENT: Self = Self(Cow::Borrowed("b27b9e16-41d0-486a-90cf-b0681f9a0056"));
    pub const DONE: Self = Self(Cow::Borrowed("93bb59f3-2088-4d63-adb0-ffc27db7fc25"));

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    #[serde(rename = "external:tracer")]
    External,
    Run,
    User,
}

pub fn valid_artifact_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// The entry version stays fixed for the duration of this visit to the state.
#[derive(Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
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
