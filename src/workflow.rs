//! The fixed tracer workflow.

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

    pub fn available_actions(&self) -> &'static [Action] {
        if self == &Self::IMPLEMENT {
            &[Action::Complete]
        } else {
            &[]
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Complete,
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
        action: Action,
        issue_version: i64,
        base_version: i64,
    ) -> Result<Self, TransitionError> {
        if base_version != issue_version {
            return Err(TransitionError::StaleVersion);
        }
        if !self.state.available_actions().contains(&action) {
            return Err(TransitionError::ActionUnavailable);
        }
        let entry_version = issue_version
            .checked_add(1)
            .ok_or(TransitionError::VersionExhausted)?;
        let state = match action {
            Action::Complete => WorkflowStateId::DONE,
        };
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
        assert_eq!(INITIAL.state.available_actions(), &[Action::Complete]);
        assert_eq!(
            INITIAL.transition(Action::Complete, 3, 1),
            Err(TransitionError::StaleVersion)
        );
        let next = INITIAL.transition(Action::Complete, 3, 3).unwrap();
        assert_eq!(next.state, WorkflowStateId::DONE);
        assert_eq!(next.entry_version, 4);
        assert_eq!(INITIAL.entry_version, 1);
    }

    #[test]
    fn a_lost_transition_response_cannot_create_a_second_entry() {
        let done = INITIAL.transition(Action::Complete, 1, 1).unwrap();
        assert!(done.state.available_actions().is_empty());
        assert_eq!(
            done.transition(Action::Complete, 2, 1),
            Err(TransitionError::StaleVersion)
        );
        assert_eq!(
            done.transition(Action::Complete, 2, 2),
            Err(TransitionError::ActionUnavailable)
        );
    }

    #[test]
    fn an_exhausted_sqlite_version_cannot_wrap_to_an_older_entry() {
        assert_eq!(
            INITIAL.transition(Action::Complete, i64::MAX, i64::MAX),
            Err(TransitionError::VersionExhausted)
        );
    }
}
