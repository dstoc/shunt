//! Membership in an external actor's subscription to one explicit issue.
//! Snapshots use current workflow state. Replay and tail use the state recorded at each change.

use crate::workflow::WorkflowStateId;
use uuid::Uuid;

/// Exact HTTP conflict text for an oversized actor queue snapshot.
pub const ACTOR_SNAPSHOT_LIMIT_CONFLICT: &str = "actor activity snapshot exceeds 128 issues";

pub struct IssueQuery {
    pub issue_id: Uuid,
    pub state: Option<WorkflowStateId>,
    pub kind: Option<String>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum Membership {
    Entered,
    Updated,
    Exited,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MissingTransitionSource;

impl IssueQuery {
    fn matches_state(&self, state: Option<&WorkflowStateId>) -> bool {
        self.state
            .as_ref()
            .is_none_or(|wanted| Some(wanted) == state)
    }

    pub fn matches_snapshot(&self, issue_id: Uuid, state: Option<&WorkflowStateId>) -> bool {
        self.issue_id == issue_id && self.matches_state(state)
    }

    /// The writer records the source state for a transition. Other existing
    /// changes preserve the state, and issue creation has no prior membership.
    pub fn project(
        &self,
        issue_id: Uuid,
        kind: &str,
        from_state: Option<&WorkflowStateId>,
        state: Option<&WorkflowStateId>,
    ) -> Result<Option<Membership>, MissingTransitionSource> {
        if issue_id != self.issue_id {
            return Ok(None);
        }
        let is_member = self.matches_state(state);
        let was_member = if matches!(kind, "issue_transitioned" | "issue_directly_moved") {
            self.matches_state(Some(from_state.ok_or(MissingTransitionSource)?))
        } else if kind == "proposal_approved" {
            self.matches_state(None)
        } else {
            is_member
        };
        let Some(membership) = project_membership(kind, was_member, is_member) else {
            return Ok(None);
        };
        // A state subscriber needs its membership edges even when it selects
        // only certain updates. A kind-only subscriber requests exact kinds.
        let state_edge = self.state.is_some() && membership != Membership::Updated;
        let kind_matches = self.kind.as_deref().is_none_or(|wanted| wanted == kind);
        Ok((state_edge || kind_matches).then_some(membership))
    }
}

/// Project a mutation after evaluating the query against its before and after states.
pub fn project_membership(kind: &str, before: bool, after: bool) -> Option<Membership> {
    let before = before && !matches!(kind, "issue_created" | "issue_proposed");
    match (before, after) {
        (false, true) => Some(Membership::Entered),
        (true, true) => Some(Membership::Updated),
        (true, false) => Some(Membership::Exited),
        (false, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Membership::{Entered, Exited, Updated};

    const ISSUE: Uuid = Uuid::from_u128(1);
    const OTHER: Uuid = Uuid::from_u128(2);
    const IMPLEMENT: WorkflowStateId = WorkflowStateId::IMPLEMENT;
    const DONE: WorkflowStateId = WorkflowStateId::DONE;

    fn query(state: Option<WorkflowStateId>, kind: Option<&str>) -> IssueQuery {
        IssueQuery {
            issue_id: ISSUE,
            state,
            kind: kind.map(str::to_owned),
        }
    }

    #[test]
    fn state_edges_survive_kind_filter_but_in_state_updates_must_match() {
        let q = query(Some(IMPLEMENT), Some("log_appended"));
        assert_eq!(
            q.project(ISSUE, "issue_created", None, Some(&IMPLEMENT)),
            Ok(Some(Entered))
        );
        assert_eq!(
            q.project(ISSUE, "run_started", None, Some(&IMPLEMENT)),
            Ok(None)
        );
        assert_eq!(
            q.project(ISSUE, "log_appended", None, Some(&IMPLEMENT)),
            Ok(Some(Updated))
        );
        assert_eq!(
            q.project(ISSUE, "issue_transitioned", Some(&IMPLEMENT), Some(&DONE)),
            Ok(Some(Exited))
        );
        // Cancellation and transition share an issue version, with distinct activity sequences.
        assert_eq!(
            q.project(ISSUE, "run_cancelled_before_start", None, Some(&DONE)),
            Ok(None)
        );
        assert!(!q.matches_snapshot(ISSUE, Some(&DONE)));
    }

    #[test]
    fn query_enters_done_once_and_projects_same_commit_cancellation_as_an_update() {
        let q = query(Some(DONE), None);
        assert_eq!(
            q.project(ISSUE, "issue_created", None, Some(&IMPLEMENT)),
            Ok(None)
        );
        assert_eq!(
            q.project(ISSUE, "issue_transitioned", Some(&IMPLEMENT), Some(&DONE)),
            Ok(Some(Entered))
        );
        assert_eq!(
            q.project(ISSUE, "run_cancelled_before_start", None, Some(&DONE)),
            Ok(Some(Updated))
        );
        assert!(q.matches_snapshot(ISSUE, Some(&DONE)));
    }

    #[test]
    fn kind_only_query_snapshots_current_issue_and_filters_each_notification() {
        let q = query(None, Some("run_assigned"));
        assert!(q.matches_snapshot(ISSUE, Some(&IMPLEMENT)));
        assert!(q.matches_snapshot(ISSUE, Some(&DONE)));
        assert_eq!(
            q.project(ISSUE, "issue_created", None, Some(&IMPLEMENT)),
            Ok(None)
        );
        assert_eq!(
            q.project(ISSUE, "run_assigned", None, Some(&IMPLEMENT)),
            Ok(Some(Updated))
        );
        assert_eq!(
            q.project(ISSUE, "issue_transitioned", Some(&IMPLEMENT), Some(&DONE)),
            Ok(None)
        );
    }

    #[test]
    fn unrelated_issue_is_excluded_from_snapshot_and_changes() {
        let q = query(Some(IMPLEMENT), None);
        assert!(!q.matches_snapshot(OTHER, Some(&IMPLEMENT)));
        assert_eq!(
            q.project(OTHER, "issue_created", None, Some(&IMPLEMENT)),
            Ok(None)
        );
        assert_eq!(
            q.project(OTHER, "issue_transitioned", Some(&IMPLEMENT), Some(&DONE)),
            Ok(None)
        );
    }

    #[test]
    fn a_transition_requires_its_recorded_source_state() {
        let q = query(Some(DONE), None);
        assert_eq!(
            q.project(ISSUE, "issue_transitioned", None, Some(&DONE)),
            Err(MissingTransitionSource)
        );
    }
}
