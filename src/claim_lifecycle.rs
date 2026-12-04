//! Effective issue status and per-claim settlement rules for state agents.

use std::num::NonZeroU32;

/// The category supplied by the issue's workflow definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateCategory {
    Terminal,
    Backlog,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueStatus {
    Quarantined,
    Terminal,
    Backlog,
    Claimed,
    Blocked,
    Parked,
    Ready,
}

pub struct IssueStatusInput {
    pub quarantined: bool,
    /// Ignored while quarantined. An issue awaiting entry can supply its requested category.
    pub category: StateCategory,
    /// A live claim for this issue's current state entry.
    pub has_live_claim: bool,
    /// At least one effective blocker after dependency resolution.
    pub has_effective_blocker: bool,
    pub parked: bool,
}

impl IssueStatusInput {
    /// Routing and pickup holds are evaluated separately from effective status.
    pub fn effective_status(&self) -> IssueStatus {
        match self {
            Self {
                quarantined: true, ..
            } => IssueStatus::Quarantined,
            Self {
                category: StateCategory::Terminal,
                ..
            } => IssueStatus::Terminal,
            Self {
                category: StateCategory::Backlog,
                ..
            } => IssueStatus::Backlog,
            Self {
                has_live_claim: true,
                ..
            } => IssueStatus::Claimed,
            Self {
                has_effective_blocker: true,
                ..
            } => IssueStatus::Blocked,
            Self { parked: true, .. } => IssueStatus::Parked,
            _ => IssueStatus::Ready,
        }
    }
}

/// An event the caller has validated for this exact claim and state entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimEnd {
    AgentTransition,
    ConfirmedBlockerHandoff,
    /// An external transition, cancellation, direct revocation, or loss of authority.
    Revoked,
    OfflineGraceExpired,
    AgentExited,
    AgentCrashed,
    ExecutionTimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    ReleasedByTransition,
    ReleasedToBlocker,
    Revoked,
    Expired,
    Stalled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrikeChange {
    Clear,
    Preserve,
    Add { consecutive: u32, park: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settlement {
    pub outcome: ClaimOutcome,
    pub strikes: StrikeChange,
}

pub struct Claim {
    outcome: Option<ClaimOutcome>,
}

impl Claim {
    pub fn live() -> Self {
        Self { outcome: None }
    }

    pub fn outcome(&self) -> Option<ClaimOutcome> {
        self.outcome
    }

    /// Apply the classified event once. For run-wide events, apply it to each
    /// affected claim with that issue's own strike count and limit.
    /// A caller storing this decision must commit the outcome and effect together.
    pub fn settle(
        &mut self,
        end: ClaimEnd,
        consecutive_strikes: u32,
        strike_limit: NonZeroU32,
    ) -> Option<Settlement> {
        if self.outcome.is_some() {
            return None;
        }
        let (outcome, strikes) = match end {
            ClaimEnd::AgentTransition => (ClaimOutcome::ReleasedByTransition, StrikeChange::Clear),
            ClaimEnd::ConfirmedBlockerHandoff => {
                (ClaimOutcome::ReleasedToBlocker, StrikeChange::Clear)
            }
            ClaimEnd::Revoked => (ClaimOutcome::Revoked, StrikeChange::Preserve),
            ClaimEnd::OfflineGraceExpired => (ClaimOutcome::Expired, StrikeChange::Preserve),
            ClaimEnd::AgentExited | ClaimEnd::AgentCrashed | ClaimEnd::ExecutionTimedOut => {
                let consecutive = consecutive_strikes.saturating_add(1);
                let park = consecutive >= strike_limit.get();
                (
                    ClaimOutcome::Stalled,
                    StrikeChange::Add { consecutive, park },
                )
            }
        };
        self.outcome = Some(outcome);
        Some(Settlement { outcome, strikes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_status_uses_the_first_matching_condition() {
        let mut issue = IssueStatusInput {
            quarantined: true,
            category: StateCategory::Terminal,
            has_live_claim: true,
            has_effective_blocker: true,
            parked: true,
        };
        assert_eq!(issue.effective_status(), IssueStatus::Quarantined);
        issue.quarantined = false;
        assert_eq!(issue.effective_status(), IssueStatus::Terminal);
        issue.category = StateCategory::Backlog;
        assert_eq!(issue.effective_status(), IssueStatus::Backlog);
        issue.has_effective_blocker = false;
        assert_eq!(issue.effective_status(), IssueStatus::Backlog);
        issue.has_effective_blocker = true;
        issue.category = StateCategory::Active;
        assert_eq!(issue.effective_status(), IssueStatus::Claimed);
        issue.has_live_claim = false;
        assert_eq!(issue.effective_status(), IssueStatus::Blocked);
        issue.has_effective_blocker = false;
        assert_eq!(issue.effective_status(), IssueStatus::Parked);
        issue.parked = false;
        assert_eq!(issue.effective_status(), IssueStatus::Ready);
    }

    #[test]
    fn progress_clears_strikes_and_final_outcomes_survive_later_run_events() {
        let limit = NonZeroU32::new(3).unwrap();
        for (event, outcome, strikes) in [
            (
                ClaimEnd::AgentTransition,
                ClaimOutcome::ReleasedByTransition,
                StrikeChange::Clear,
            ),
            (
                ClaimEnd::ConfirmedBlockerHandoff,
                ClaimOutcome::ReleasedToBlocker,
                StrikeChange::Clear,
            ),
            (
                ClaimEnd::Revoked,
                ClaimOutcome::Revoked,
                StrikeChange::Preserve,
            ),
            (
                ClaimEnd::OfflineGraceExpired,
                ClaimOutcome::Expired,
                StrikeChange::Preserve,
            ),
        ] {
            let mut old = Claim::live();
            assert_eq!(
                old.settle(event, 2, limit),
                Some(Settlement { outcome, strikes })
            );
            assert_eq!(old.settle(event, 2, limit), None);
            assert_eq!(old.settle(ClaimEnd::AgentCrashed, 2, limit), None);
            assert_eq!(old.outcome(), Some(outcome));
            assert_eq!(Claim::live().outcome(), None);
        }
    }

    #[test]
    fn each_run_failure_strikes_only_the_remaining_live_claims_once() {
        let limit = NonZeroU32::new(3).unwrap();
        for event in [
            ClaimEnd::AgentExited,
            ClaimEnd::AgentCrashed,
            ClaimEnd::ExecutionTimedOut,
        ] {
            let mut revoked = Claim::live();
            revoked.settle(ClaimEnd::Revoked, 2, limit).unwrap();
            let mut claims = [revoked, Claim::live(), Claim::live(), Claim::live()];
            assert_eq!(claims[0].settle(event, 2, limit), None);
            assert_eq!(claims[0].outcome(), Some(ClaimOutcome::Revoked));
            for (claim, prior) in claims[1..].iter_mut().zip(0..3) {
                let consecutive = prior + 1;
                assert_eq!(
                    claim.settle(event, prior, limit),
                    Some(Settlement {
                        outcome: ClaimOutcome::Stalled,
                        strikes: StrikeChange::Add {
                            consecutive,
                            park: consecutive == 3
                        },
                    })
                );
                assert_eq!(claim.settle(event, consecutive, limit), None);
                assert_eq!(claim.outcome(), Some(ClaimOutcome::Stalled));
            }
        }
    }
}
