//! One authenticated runner's current declaration. The Store supplies that runner's
//! frozen reservations and serializes admission. This module owns no reservations.

use crate::routing::ModelEffort;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

pub const MAX_BACKOFF_SECONDS: u16 = 3600;
/// The built-in declaration invokes a trusted local command.
pub const LOCAL_COMMAND_HARNESS: &str = "local-command";

/// A runner-configured label, not a command, model, provider or capacity group.
pub fn valid_harness(harness: &str) -> bool {
    crate::context::validate_id(harness, "invalid harness ID").is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    version: u16,
    sequence: u64,
    total_slots: u16,
    groups: Vec<Group>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled_agents: Option<Vec<EnabledAgent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backoff_seconds: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnabledAgent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    pub project_id: String,
    pub workflow: String,
    pub state: String,
}

impl EnabledAgent {
    fn valid(&self) -> bool {
        self.instance_id.as_deref().is_none_or(|id| {
            (1..=64).contains(&id.len())
                && id.as_bytes()[0].is_ascii_alphanumeric()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) && crate::context::validate_id(&self.project_id, "invalid project ID").is_ok()
            && crate::context::parse_canonical_uuid(&self.workflow).is_some()
            && crate::context::parse_canonical_uuid(&self.state).is_some()
    }
}

impl std::str::FromStr for EnabledAgent {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid =
            "expected [INSTANCE_ID/]PROJECT_ID/WORKFLOW_UUID/STATE_UUID using canonical IDs";
        let (instance_id, value) = if value.bytes().filter(|&b| b == b'/').count() == 3 {
            let (instance, value) = value.split_once('/').ok_or(invalid)?;
            (Some(instance.to_owned()), value)
        } else {
            (None, value)
        };
        let (project_id, rest) = value.split_once('/').ok_or(invalid)?;
        let (workflow, state) = rest.split_once('/').ok_or(invalid)?;
        let scope = Self {
            instance_id,
            project_id: project_id.into(),
            workflow: workflow.into(),
            state: state.into(),
        };
        scope.valid().then_some(scope).ok_or(invalid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Group {
    id: String,
    slots: u16,
    pairs: Vec<Pair>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    model: String,
    effort: String,
    harness: String,
}

impl Pair {
    fn as_pair(&self) -> ModelEffort<'_> {
        ModelEffort {
            model: &self.model,
            effort: &self.effort,
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ReservationState {
    Pending,
    /// Includes settled or interrupted executions still awaiting stop evidence.
    Admitted,
}

#[derive(Debug, Copy, Clone)]
pub struct Charge<'a> {
    pub group: &'a str,
    pub pair: ModelEffort<'a>,
    pub state: ReservationState,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Rejected {
    UnsupportedVersion,
    InvalidSequence,
    InvalidGroup,
    InvalidPair,
    DuplicatePair,
    ChargedGroupChanged,
    StaleGeneration,
    InvalidEnabledAgents,
    InvalidBackoff,
}

impl Declaration {
    pub fn local_command() -> Self {
        let choice = crate::protocol::FIXED_CHOICE;
        Self {
            version: 1,
            sequence: 1,
            total_slots: 1,
            enabled_agents: None,
            backoff_seconds: None,
            groups: vec![Group {
                id: "local".into(),
                slots: 1,
                pairs: vec![Pair {
                    model: choice.model.into(),
                    effort: choice.effort.into(),
                    harness: LOCAL_COMMAND_HARNESS.into(),
                }],
            }],
        }
    }
    pub fn backoff_seconds(&self) -> Option<u16> {
        self.backoff_seconds
    }

    pub fn total_slots(&self) -> u16 {
        self.total_slots
    }
    pub fn with_enabled_agents(mut self, scopes: Option<Vec<EnabledAgent>>) -> Self {
        self.enabled_agents = scopes;
        self
    }

    pub fn enabled_agents(&self) -> Option<&[EnabledAgent]> {
        self.enabled_agents.as_deref()
    }

    pub fn permits_agent(&self, project: &str, workflow: &str, state: &str) -> bool {
        self.enabled_agents().is_none_or(|scopes| {
            scopes.iter().any(|scope| {
                scope.project_id == project && scope.workflow == workflow && scope.state == state
            })
        })
    }
    pub fn capabilities(&self) -> impl Iterator<Item = ModelEffort<'_>> {
        self.groups
            .iter()
            .flat_map(|g| g.pairs.iter().map(Pair::as_pair))
    }
    pub fn harness_for(&self, pair: ModelEffort<'_>) -> Option<&str> {
        self.groups
            .iter()
            .flat_map(|group| &group.pairs)
            .find(|candidate| candidate.as_pair() == pair)
            .map(|candidate| candidate.harness.as_str())
    }

    fn group_for(&self, pair: ModelEffort<'_>) -> Option<&Group> {
        self.groups
            .iter()
            .find(|g| g.pairs.iter().any(|p| p.as_pair() == pair))
    }

    /// Compare scheduling-visible declarations, not heartbeat sequence or list order.
    pub fn same_advertised_capabilities(&self, other: &Self) -> bool {
        type GroupShape<'a> = (&'a str, u16, Vec<(ModelEffort<'a>, &'a str)>);
        fn shape(d: &Declaration) -> (u16, Vec<GroupShape<'_>>) {
            let mut groups = d
                .groups
                .iter()
                .filter(|g| !g.pairs.is_empty() && g.slots != 0 && d.total_slots != 0)
                .map(|g| {
                    let mut pairs: Vec<_> = g
                        .pairs
                        .iter()
                        .map(|p| (p.as_pair(), p.harness.as_str()))
                        .collect();
                    pairs.sort_unstable();
                    (g.id.as_str(), g.slots, pairs)
                })
                .collect::<Vec<_>>();
            groups.sort_unstable();
            // Withdrawn groups still charge the runner-wide ceiling while their
            // reservations live, so the sum of advertised group slots is not its limit.
            (d.total_slots, groups)
        }
        let own = shape(self);
        let previous = shape(other);
        let empty = |d: &Self, groups: &[GroupShape<'_>]| {
            groups.is_empty() || d.enabled_agents().is_some_and(<[_]>::is_empty)
        };
        if empty(self, &own.1) && empty(other, &previous.1) {
            return true;
        }
        own == previous
            && self
                .enabled_agents
                .as_ref()
                .map(|scopes| scopes.iter().collect::<BTreeSet<_>>())
                == other
                    .enabled_agents
                    .as_ref()
                    .map(|scopes| scopes.iter().collect::<BTreeSet<_>>())
    }

    fn validate(&self, charges: &[Charge<'_>]) -> Result<(), Rejected> {
        if self.version != 1 {
            return Err(Rejected::UnsupportedVersion);
        }
        if self
            .backoff_seconds
            .is_some_and(|seconds| !(1..=MAX_BACKOFF_SECONDS).contains(&seconds))
        {
            return Err(Rejected::InvalidBackoff);
        }
        if self.sequence == 0 {
            return Err(Rejected::InvalidSequence);
        }
        if let Some(scopes) = self.enabled_agents() {
            let mut unique = BTreeSet::new();
            if scopes
                .iter()
                .any(|scope| !scope.valid() || !unique.insert(scope))
            {
                return Err(Rejected::InvalidEnabledAgents);
            }
        }
        let mut groups = BTreeSet::new();
        let mut pairs = BTreeMap::new();
        for g in &self.groups {
            if g.id.trim().is_empty() || !groups.insert(g.id.as_str()) {
                return Err(Rejected::InvalidGroup);
            }
            for p in &g.pairs {
                if p.model.trim().is_empty()
                    || p.effort.trim().is_empty()
                    || !valid_harness(&p.harness)
                {
                    return Err(Rejected::InvalidPair);
                }
                if pairs.insert(p.as_pair(), g.id.as_str()).is_some() {
                    return Err(Rejected::DuplicatePair);
                }
            }
        }
        for charge in charges {
            // An empty group can retain its identity through capability withdrawal.
            if !groups.contains(charge.group)
                || pairs
                    .get(&charge.pair)
                    .is_some_and(|&group| group != charge.group)
            {
                return Err(Rejected::ChargedGroupChanged);
            }
        }
        Ok(())
    }

    fn available_group<'a>(
        &self,
        pair: ModelEffort<'_>,
        used: impl Iterator<Item = Charge<'a>> + Clone,
    ) -> Option<&str> {
        let group = self.group_for(pair)?;
        if used.clone().count() >= usize::from(self.total_slots)
            || used.filter(|c| c.group == group.id).count() >= usize::from(group.slots)
        {
            return None;
        }
        Some(&group.id)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunnerConnection {
    current: Option<(Uuid, Arc<Declaration>)>,
}

impl RunnerConnection {
    /// Server-generated generations are fresh across reconnects and server restarts.
    pub fn open(
        &mut self,
        declaration: Declaration,
        charges: &[Charge<'_>],
    ) -> Result<Uuid, Rejected> {
        declaration.validate(charges)?;
        if declaration.backoff_seconds().is_some() {
            return Err(Rejected::InvalidBackoff);
        }
        let generation = Uuid::new_v4();
        self.current = Some((generation, Arc::new(declaration)));
        Ok(generation)
    }

    /// Each update is a full replacement. A rejected update preserves the last accepted one.
    pub fn replace(
        &mut self,
        generation: Uuid,
        declaration: Declaration,
        charges: &[Charge<'_>],
    ) -> Result<(), Rejected> {
        let Some((_, old)) = self.current.as_mut().filter(|(g, _)| *g == generation) else {
            return Err(Rejected::StaleGeneration);
        };
        if declaration.sequence <= old.sequence {
            return Err(Rejected::InvalidSequence);
        }
        declaration.validate(charges)?;
        *old = Arc::new(declaration);
        Ok(())
    }

    /// Capture with policy-visible inputs and compare again before claim.
    /// Capacity charges can also change while this revision stays the same.
    pub fn declaration(&self) -> Option<&Declaration> {
        self.current.as_ref().map(|(_, d)| d.as_ref())
    }

    pub fn revision(&self) -> Option<(Uuid, u64)> {
        self.current
            .as_ref()
            .map(|(generation, declaration)| (*generation, declaration.sequence))
    }

    pub fn close(&mut self, generation: Uuid) -> bool {
        if self.current.as_ref().is_some_and(|(g, _)| *g == generation) {
            self.current = None;
            true
        } else {
            false
        }
    }

    /// Freeze the returned group with the assignment in the claiming transaction.
    pub fn claim_group(&self, pair: ModelEffort<'_>, charges: &[Charge<'_>]) -> Option<&str> {
        let (_, declaration) = self.current.as_ref()?;
        declaration.available_group(pair, charges.iter().copied())
    }

    /// Keep one authenticated global generation but expose only this store's scopes.
    pub fn for_instance(&self, instance: &str) -> Option<Self> {
        let (generation, declaration) = self.current.as_ref()?;
        let mut declaration = Declaration::clone(declaration);
        let mut scopes = declaration.enabled_agents.take()?;
        scopes.retain(|scope| scope.instance_id.as_deref() == Some(instance));
        if scopes.is_empty() {
            return None;
        }
        for scope in &mut scopes {
            scope.instance_id = None;
        }
        declaration.enabled_agents = Some(scopes);
        Some(Self {
            current: Some((*generation, Arc::new(declaration))),
        })
    }

    /// Capacity check only for a pending run loaded by the caller. Exact retries
    /// of an already admitted start take the existing ownership path.
    pub fn can_start_pending(&self, frozen: Charge<'_>, charges: &[Charge<'_>]) -> bool {
        let admitted = charges
            .iter()
            .copied()
            .filter(|c| c.state == ReservationState::Admitted);
        frozen.state == ReservationState::Pending
            && self.current.as_ref().is_some_and(|(_, declaration)| {
                declaration.available_group(frozen.pair, admitted) == Some(frozen.group)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ONE: &str = include_str!("../tests/fixtures/runner-declaration/v1/local-command.json");
    const SHARED: &str = include_str!("../tests/fixtures/runner-declaration/v1/shared-limits.json");
    const LOCAL: ModelEffort = ModelEffort {
        model: "local-command",
        effort: "fixed",
    };
    const HIGH: ModelEffort = ModelEffort {
        model: "fixture-a",
        effort: "high",
    };
    const LOW: ModelEffort = ModelEffort {
        model: "fixture-a",
        effort: "low",
    };
    const B: ModelEffort = ModelEffort {
        model: "fixture-b",
        effort: "low",
    };

    fn declaration(fixture: &str) -> Declaration {
        serde_json::from_str(fixture).unwrap()
    }
    fn update(fixture: &str, seq: u64, change: impl FnOnce(&mut Value)) -> Declaration {
        let mut v: Value = serde_json::from_str(fixture).unwrap();
        v["sequence"] = json!(seq);
        change(&mut v);
        serde_json::from_value(v).unwrap()
    }
    fn pending(pair: ModelEffort<'static>, group: &'static str) -> Charge<'static> {
        Charge {
            pair,
            group,
            state: ReservationState::Pending,
        }
    }

    #[test]
    fn one_slot_daemon_claims_once_and_starts_its_reserved_pair() {
        let mut state = RunnerConnection::default();
        state.open(declaration(ONE), &[]).unwrap();
        let run = pending(LOCAL, "local");
        assert_eq!(state.claim_group(LOCAL, &[]), Some("local"));
        assert_eq!(state.claim_group(HIGH, &[]), None);
        assert_eq!(state.claim_group(LOCAL, &[run]), None);
        assert!(state.can_start_pending(run, &[run]));
    }

    #[test]
    fn rejects_ambiguous_mappings_and_unsupported_versions_atomically() {
        let mut state = RunnerConnection::default();
        let g = state.open(declaration(ONE), &[]).unwrap();
        let ambiguous = update(SHARED, 2, |v| {
            v["groups"][1]["pairs"][0] = v["groups"][0]["pairs"][1].clone();
            v["groups"][1]["pairs"][0]["harness"] = json!("different-harness");
        });
        assert_eq!(
            state.replace(g, ambiguous, &[]),
            Err(Rejected::DuplicatePair)
        );
        let invalid_harness = update(ONE, 2, |v| {
            v["groups"][0]["pairs"][0]["harness"] = json!("bad path")
        });
        assert_eq!(
            state.replace(g, invalid_harness, &[]),
            Err(Rejected::InvalidPair)
        );
        let renamed = update(ONE, 2, |v| {
            v["groups"][0]["pairs"][0]["harness"] = json!("other-harness")
        });
        assert!(!renamed.same_advertised_capabilities(state.declaration().unwrap()));
        assert_eq!(renamed.harness_for(LOCAL), Some("other-harness"));
        let bad = update(ONE, 2, |v| v["version"] = json!(2));
        assert_eq!(
            state.replace(g, bad, &[]),
            Err(Rejected::UnsupportedVersion)
        );
        assert_eq!(state.claim_group(LOCAL, &[]), Some("local"));
        state.replace(g, update(ONE, 2, |_| {}), &[]).unwrap();
    }

    #[test]
    fn stale_close_and_update_cannot_replace_a_new_connection() {
        let mut state = RunnerConnection::default();
        let old = state.open(declaration(ONE), &[]).unwrap();
        let current = state.open(declaration(SHARED), &[]).unwrap();
        assert!(!state.close(old));
        assert_eq!(state.revision(), Some((current, 1)));
        assert_eq!(
            state.replace(old, update(ONE, 99, |_| {}), &[]),
            Err(Rejected::StaleGeneration)
        );
        state
            .replace(current, update(SHARED, 3, |_| {}), &[])
            .unwrap();
        assert_eq!(
            state.replace(current, update(ONE, 2, |_| {}), &[]),
            Err(Rejected::InvalidSequence)
        );
        assert_eq!(state.claim_group(HIGH, &[]), Some("a"));
        assert_eq!(state.revision(), Some((current, 3)));
        assert!(state.close(current));
        assert_eq!(state.revision(), None);
        assert_eq!(state.claim_group(HIGH, &[]), None);
        assert_eq!(
            state.replace(current, update(SHARED, 4, |_| {}), &[]),
            Err(Rejected::StaleGeneration)
        );
    }

    #[test]
    fn group_and_runner_ceilings_charge_each_pending_or_admitted_run_once() {
        let mut state = RunnerConnection::default();
        state.open(declaration(SHARED), &[]).unwrap();
        let mut charges = vec![pending(LOW, "a"); 3];
        charges.push(Charge {
            state: ReservationState::Admitted,
            ..pending(HIGH, "a")
        });
        assert_eq!(state.claim_group(HIGH, &charges), None);
        assert_eq!(state.claim_group(B, &charges), Some("b"));
        charges.extend([pending(B, "b"); 2]);
        assert_eq!(state.claim_group(B, &charges), None);
    }

    #[test]
    fn lower_ceilings_preserve_charges_and_limit_first_starts() {
        let mut state = RunnerConnection::default();
        let g = state.open(declaration(SHARED), &[]).unwrap();
        let run = pending(HIGH, "a");
        let sibling = Charge {
            state: ReservationState::Admitted,
            ..pending(LOW, "a")
        };
        let charges = [run, sibling];
        state
            .replace(
                g,
                update(SHARED, 2, |v| v["groups"][0]["slots"] = json!(1)),
                &charges,
            )
            .unwrap();
        assert_eq!(state.claim_group(LOW, &charges), None);
        assert!(!state.can_start_pending(run, &charges));
        assert!(state.can_start_pending(run, &[run]));
        assert_eq!(state.claim_group(B, &charges), Some("b"));
        state
            .replace(
                g,
                update(SHARED, 3, |v| v["total_slots"] = json!(0)),
                &charges,
            )
            .unwrap();
        assert_eq!(state.claim_group(B, &charges), None);
        assert!(!state.can_start_pending(run, &[run]));
    }

    #[test]
    fn changing_total_capacity_counts_a_reserved_withdrawn_group() {
        let mut state = RunnerConnection::default();
        let generation = state.open(declaration(SHARED), &[]).unwrap();
        let withdrawn = [Charge {
            group: "a",
            pair: HIGH,
            state: ReservationState::Admitted,
        }];
        let limited = |sequence, slots| {
            update(SHARED, sequence, |v| {
                v["groups"][0]["pairs"] = json!([]);
                v["groups"][1]["slots"] = json!(1);
                v["total_slots"] = json!(slots);
            })
        };
        state
            .replace(generation, limited(2, 2), &withdrawn)
            .unwrap();
        assert_eq!(state.claim_group(B, &withdrawn), Some("b"));
        let lower = limited(3, 1);
        assert!(!lower.same_advertised_capabilities(state.declaration().unwrap()));
        state.replace(generation, lower, &withdrawn).unwrap();
        assert_eq!(state.claim_group(B, &withdrawn), None);
    }

    #[test]
    fn withdrawal_restoration_and_group_rename_use_the_frozen_charge() {
        let mut state = RunnerConnection::default();
        let g = state.open(declaration(ONE), &[]).unwrap();
        let run = pending(LOCAL, "local");
        let charges = [run];
        let renamed = |seq| update(ONE, seq, |v| v["groups"][0]["id"] = json!("replacement"));
        assert_eq!(
            state.replace(g, renamed(2), &charges),
            Err(Rejected::ChargedGroupChanged)
        );
        state
            .replace(
                g,
                update(ONE, 2, |v| v["groups"][0]["pairs"] = json!([])),
                &charges,
            )
            .unwrap();
        assert!(!state.can_start_pending(run, &charges));
        let moved = update(ONE, 3, |v| {
            let mut other = v["groups"][0].clone();
            other["id"] = json!("replacement");
            v["groups"][0]["pairs"] = json!([]);
            v["groups"].as_array_mut().unwrap().push(other);
        });
        assert_eq!(
            state.replace(g, moved, &charges),
            Err(Rejected::ChargedGroupChanged)
        );
        assert_eq!(
            state.open(renamed(1), &charges),
            Err(Rejected::ChargedGroupChanged)
        );
        state.replace(g, update(ONE, 3, |_| {}), &charges).unwrap();
        assert!(state.can_start_pending(run, &charges));
        assert_eq!(state.claim_group(LOCAL, &charges), None);
        state.replace(g, renamed(4), &[]).unwrap();
        assert_eq!(state.claim_group(LOCAL, &[]), Some("replacement"));
    }
}
