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

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    #[serde(rename = "external:tracer")]
    External,
    Run,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub revision: u32,
    pub initial: String,
    pub states: std::collections::BTreeMap<String, StateKind>,
    pub actions: Vec<Edge>,
}

pub const DEFINITION_LIMIT: usize = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefinitionInput {
    pub initial: String,
    pub states: std::collections::BTreeMap<String, StateKind>,
    pub actions: Vec<Edge>,
}

impl DefinitionInput {
    pub fn at_revision(self, revision: u32) -> Definition {
        Definition {
            revision,
            initial: self.initial,
            states: self.states,
            actions: self.actions,
        }
    }
}

#[derive(Serialize)]
pub struct NamedDefinition {
    pub workflow_id: String,
    pub definition: Definition,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    ExternalWait,
    Work,
    Terminal,
}

impl StateKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ExternalWait => "external_wait",
            Self::Work => "work",
            Self::Terminal => "terminal",
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub actors: Vec<Actor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceRequirement>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRequirement {
    pub kind: EvidenceKind,
    pub name: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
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

impl Definition {
    pub fn validate(&self) -> anyhow::Result<()> {
        use std::collections::BTreeSet;
        anyhow::ensure!(
            self.revision >= WORKFLOW_REVISION,
            "invalid workflow revision"
        );
        anyhow::ensure!(
            self.states.contains_key(&self.initial)
                && self.states.keys().all(|id| valid_id(id))
                && self
                    .states
                    .values()
                    .filter(|kind| **kind == StateKind::Work)
                    .count()
                    <= 1,
            "invalid workflow states or initial state"
        );
        let mut ids = BTreeSet::new();
        for edge in &self.actions {
            let source = self.states.get(&edge.from);
            anyhow::ensure!(
                source.is_some()
                    && self.states.contains_key(&edge.to)
                    && (source != Some(&StateKind::Terminal) || self.returns_to_work(edge))
                    && valid_id(&edge.id)
                    && ids.insert((&edge.from, &edge.id)),
                "invalid or duplicate workflow action"
            );
            anyhow::ensure!(
                !edge.actors.is_empty()
                    && edge.actors.len() <= 2
                    && (edge.actors.len() == 1 || edge.actors[0] != edge.actors[1])
                    && (!edge.actors.contains(&Actor::Run) || source == Some(&StateKind::Work)),
                "invalid workflow action actors"
            );
            if let Some(requirement) = &edge.evidence {
                anyhow::ensure!(
                    valid_artifact_name(&requirement.name),
                    "invalid action evidence name"
                );
            }
        }
        // All cycles must pass through an external return to the single work state.
        let mut remaining: BTreeSet<_> = self.states.keys().collect();
        while !remaining.is_empty() {
            let before = remaining.len();
            let sources: BTreeSet<_> = self
                .actions
                .iter()
                .filter(|edge| !self.returns_to_work(edge) && remaining.contains(&edge.to))
                .map(|edge| &edge.from)
                .collect();
            remaining.retain(|state| sources.contains(state));
            anyhow::ensure!(
                remaining.len() < before,
                "workflow cycle must return to work through an external action"
            );
        }
        Ok(())
    }
    fn returns_to_work(&self, edge: &Edge) -> bool {
        matches!(
            self.states.get(&edge.from),
            Some(StateKind::ExternalWait | StateKind::Terminal)
        ) && self.states.get(&edge.to) == Some(&StateKind::Work)
            && edge.actors == [Actor::External]
    }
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

    #[test]
    fn cycles_require_an_external_return_to_the_single_work_state() {
        let mut definition: Definition = serde_json::from_str(
            r#"{
            "revision": 13, "initial": "build",
            "states": {"build":"work","check":"external_wait","done":"terminal"},
            "actions": [
                {"id":"submit","from":"build","to":"check","actors":["run"]},
                {"id":"accept","from":"check","to":"done","actors":["external:tracer"]}
            ]
        }"#,
        )
        .unwrap();
        assert!(definition.validate().is_ok());
        definition.actions[1].to = "build".into();
        assert!(definition.validate().is_ok());
        definition.actions[1].from = "build".into();
        assert!(definition.validate().is_err());
    }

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
