//! Select a candidate from an already evaluated policy and a single capacity snapshot.

use std::cmp::Reverse;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct ModelEffort<'a> {
    pub model: &'a str,
    pub effort: &'a str,
}

/// The caller supplies only connected, consenting runners eligible for this issue.
pub struct RunnerCapacity<'a> {
    pub runner_id: &'a str,
    pub free_slots: usize,
    pub capabilities: &'a [ModelEffort<'a>],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    InvalidPolicy,
    Waiting,
    Candidate {
        runner_id: &'a str,
        choice: ModelEffort<'a>,
    },
}

/// Prefer the most free total slots. Break ties by runner ID and then by pair
/// so input order gives no preference to any policy choice. The caller must
/// recheck eligibility and capacity when it commits a claim.
pub fn select<'a>(acceptable: &[ModelEffort<'a>], runners: &[RunnerCapacity<'a>]) -> Selection<'a> {
    if acceptable.is_empty()
        || acceptable
            .iter()
            .any(|choice| choice.model.trim().is_empty() || choice.effort.trim().is_empty())
    {
        return Selection::InvalidPolicy;
    }

    let candidates = runners
        .iter()
        .filter(|runner| runner.free_slots > 0)
        .flat_map(|runner| {
            runner
                .capabilities
                .iter()
                .filter(|pair| acceptable.contains(pair))
                .map(|pair| (Reverse(runner.free_slots), runner.runner_id, *pair))
        });
    match candidates.min() {
        Some((_, runner_id, choice)) => Selection::Candidate { runner_id, choice },
        None => Selection::Waiting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ModelEffort<'static> = ModelEffort {
        model: "a",
        effort: "high",
    };
    const B: ModelEffort<'static> = ModelEffort {
        model: "b",
        effort: "low",
    };

    fn runner<'a>(
        runner_id: &'a str,
        free_slots: usize,
        capabilities: &'a [ModelEffort<'a>],
    ) -> RunnerCapacity<'a> {
        RunnerCapacity {
            runner_id,
            free_slots,
            capabilities,
        }
    }

    #[test]
    fn empty_or_partially_invalid_policy_is_rejected() {
        let runners = [runner("r", 1, &[A])];
        assert_eq!(select(&[], &runners), Selection::InvalidPolicy);
        for invalid in [
            ModelEffort { model: "", ..A },
            ModelEffort { effort: "  ", ..A },
        ] {
            assert_eq!(select(&[A, invalid], &runners), Selection::InvalidPolicy);
        }
    }

    #[test]
    fn waits_for_an_exact_pair_with_free_capacity() {
        let wrong_pairs = [
            ModelEffort {
                model: B.model,
                ..A
            },
            ModelEffort {
                effort: B.effort,
                ..A
            },
        ];
        assert_eq!(select(&[A], &[]), Selection::Waiting);
        assert_eq!(
            select(&[A], &[runner("r", 2, &wrong_pairs)]),
            Selection::Waiting
        );
        assert_eq!(select(&[A], &[runner("r", 0, &[A])]), Selection::Waiting);
    }

    #[test]
    fn any_acceptable_pair_can_use_the_runner_with_more_space() {
        let runners = [runner("r1", 1, &[A]), runner("r2", 2, &[B])];
        assert_eq!(
            select(&[A, B], &runners),
            Selection::Candidate {
                runner_id: "r2",
                choice: B
            }
        );
    }

    #[test]
    fn tied_candidates_are_stable_under_reordering_and_duplication() {
        let expected = Selection::Candidate {
            runner_id: "r1",
            choice: A,
        };
        let first = [runner("r2", 1, &[B]), runner("r1", 1, &[B, A])];
        let second = [runner("r1", 1, &[A, B, A]), runner("r2", 1, &[B])];
        assert_eq!(select(&[B, A], &first), expected);
        assert_eq!(select(&[A, B, B], &second), expected);
    }
}
