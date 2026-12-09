//! Shared workflow definitions. Validation here concerns the definition itself.
//! The writer must check live references and authority in its transaction.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::workflow::{valid_artifact_name, valid_id};

pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
const MAX_STATES: usize = 64;
const MAX_TRANSITIONS: usize = 256;
const MAX_ACTORS: usize = 16;
pub use shunt_api::routed::MAX_REQUIREMENTS;
const MAX_DESCRIPTION_BYTES: usize = 4096;

// A startup file can spell UUIDs without hyphens and use a one-digit revision.
// Budget the extra bytes needed by its compact, canonical editor response.
pub const MAX_WORKFLOW_EDIT_BYTES: usize =
    MAX_DEFINITION_BYTES + 4 * (2 + MAX_STATES + 3 * MAX_TRANSITIONS) + 9;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct WorkflowSummary {
    pub id: Uuid,
    pub name: String,
    pub revision: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct WorkflowPage {
    pub items: Vec<WorkflowSummary>,
    pub next_after: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub id: Uuid,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default)]
    pub revision: u32,
    pub initial_state_id: Uuid,
    pub states: Vec<State>,
    pub transitions: Vec<Transition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub id: Uuid,
    pub name: String,
    pub position: u32,
    pub category: StateCategory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum StateCategory {
    Backlog,
    Active,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub id: Uuid,
    pub action: String,
    pub source_state_id: Uuid,
    pub destination_state_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub actors: Option<Vec<ActionActor>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<ArtifactRequirement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionActor {
    User,
    Agent,
    External { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRequirement {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub kind: Option<ArtifactKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub content_type_prefix: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Text,
    Link,
    PullRequest,
    File,
    Folder,
}

impl ArtifactKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Link => "link",
            Self::PullRequest => "pull_request",
            Self::File => "file",
            Self::Folder => "folder",
        }
    }
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "pull_request" => Some(Self::PullRequest),
            "file" => Some(Self::File),
            "folder" => Some(Self::Folder),
            _ => None,
        }
    }
    pub const fn is_blob(self) -> bool {
        !matches!(self, Self::Folder)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DefinitionError {
    #[error("workflow definition exceeds the byte limit")]
    TooLarge,
    #[error("invalid workflow definition JSON")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(&'static str),
}

impl WorkflowDefinition {
    pub fn parse_json(bytes: &[u8]) -> Result<Self, DefinitionError> {
        if bytes.len() > MAX_DEFINITION_BYTES {
            return Err(DefinitionError::TooLarge);
        }
        let definition: Self = serde_json::from_slice(bytes)?;
        definition.validate()?;
        Ok(definition)
    }

    pub fn validate(&self) -> Result<(), DefinitionError> {
        use DefinitionError::Invalid;
        if self.id.is_nil() || self.revision == 0 || !valid_name(&self.name) {
            return Err(Invalid("invalid workflow identity, revision, or name"));
        }
        if self
            .description
            .as_ref()
            .is_some_and(|text| text.len() > MAX_DESCRIPTION_BYTES)
        {
            return Err(Invalid("workflow description exceeds the byte limit"));
        }
        if self.states.is_empty()
            || self.states.len() > MAX_STATES
            || self.transitions.len() > MAX_TRANSITIONS
        {
            return Err(Invalid("invalid number of workflow states or transitions"));
        }

        let mut state_ids = HashSet::new();
        let mut state_names = HashSet::new();
        for state in &self.states {
            if state.id.is_nil() || !state_ids.insert(state.id) {
                return Err(Invalid("invalid or duplicate workflow state ID"));
            }
            if !valid_name(&state.name) || !state_names.insert(state.name.as_str()) {
                return Err(Invalid("invalid or duplicate workflow state name"));
            }
        }
        if !self.states.iter().any(|state| {
            state.id == self.initial_state_id && state.category != StateCategory::Terminal
        }) {
            return Err(Invalid(
                "initial state must reference a backlog or active state",
            ));
        }

        let mut transition_ids = HashSet::new();
        let mut source_actions = HashSet::new();
        for transition in &self.transitions {
            if transition.id.is_nil() || !transition_ids.insert(transition.id) {
                return Err(Invalid("invalid or duplicate workflow transition ID"));
            }
            if transition.source_state_id == transition.destination_state_id {
                return Err(Invalid(
                    "workflow transition cannot return to its own state",
                ));
            }
            if !state_ids.contains(&transition.source_state_id)
                || !state_ids.contains(&transition.destination_state_id)
            {
                return Err(Invalid("workflow transition references an unknown state"));
            }
            // Use Unicode case mappings so command names such as Édit and édit
            // compete at the same source. State and workflow names are exact.
            if !valid_name(&transition.action)
                || !source_actions.insert((
                    transition.source_state_id,
                    transition.action.to_lowercase().to_uppercase(),
                ))
            {
                return Err(Invalid(
                    "invalid or ambiguous action name at this source state",
                ));
            }
            transition.validate_requirements()?;
        }
        Ok(())
    }
}

impl Transition {
    fn validate_requirements(&self) -> Result<(), DefinitionError> {
        use DefinitionError::Invalid;
        if let Some(actors) = &self.actors {
            let mut seen = HashSet::new();
            if actors.is_empty()
                || actors.len() > MAX_ACTORS
                || actors.iter().any(|actor| {
                    matches!(actor, ActionActor::External { name } if !valid_id(name))
                        || !seen.insert(actor)
                })
            {
                return Err(Invalid("invalid or duplicate action actor restriction"));
            }
        }
        if self.requirements.len() > MAX_REQUIREMENTS {
            return Err(Invalid("too many artifact requirements"));
        }
        let mut names = HashSet::new();
        for requirement in &self.requirements {
            if !valid_artifact_name(&requirement.name) || !names.insert(requirement.name.as_str()) {
                return Err(Invalid("invalid or duplicate required artifact name"));
            }
            if let Some(prefix) = &requirement.content_type_prefix {
                let has_content_type = matches!(
                    requirement.kind,
                    None | Some(ArtifactKind::Text | ArtifactKind::File)
                );
                if !has_content_type || !valid_content_type_prefix(prefix) {
                    return Err(Invalid("invalid content-type prefix for required artifact"));
                }
            }
        }
        Ok(())
    }
}

/// Validate each workflow and enforce instance-wide IDs within each record kind.
pub fn validate_instance_definitions(
    workflows: &[WorkflowDefinition],
) -> Result<(), DefinitionError> {
    let mut workflow_ids = HashSet::new();
    let mut workflow_names = HashSet::new();
    let mut state_ids = HashSet::new();
    let mut transition_ids = HashSet::new();
    for workflow in workflows {
        workflow.validate()?;
        if !workflow_ids.insert(workflow.id) || !workflow_names.insert(workflow.name.as_str()) {
            return Err(DefinitionError::Invalid(
                "duplicate workflow ID or name in this instance",
            ));
        }
        if workflow
            .states
            .iter()
            .any(|state| !state_ids.insert(state.id))
        {
            return Err(DefinitionError::Invalid(
                "duplicate workflow state ID in this instance",
            ));
        }
        if workflow
            .transitions
            .iter()
            .any(|transition| !transition_ids.insert(transition.id))
        {
            return Err(DefinitionError::Invalid(
                "duplicate workflow transition ID in this instance",
            ));
        }
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    valid_artifact_name(name) && name == name.trim()
}

fn valid_content_type_prefix(prefix: &str) -> bool {
    let token = |value: &str| {
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'+-.^_`|~".contains(&b))
    };
    prefix.len() <= 128
        && prefix
            .split_once('/')
            .is_some_and(|(major, minor)| !major.is_empty() && token(major) && token(minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> WorkflowDefinition {
        graph_with_ids("Delivery", Uuid::from_u128)
    }

    fn graph_with_ids(name: &str, id: impl Fn(u128) -> Uuid) -> WorkflowDefinition {
        WorkflowDefinition {
            id: id(1),
            name: name.into(),
            description: Some("Shared issue delivery".into()),
            revision: 1,
            initial_state_id: id(2),
            states: [
                (2, "Backlog", StateCategory::Backlog),
                (3, "Implement", StateCategory::Active),
                (4, "Check", StateCategory::Active),
                (5, "Done", StateCategory::Terminal),
            ]
            .into_iter()
            .enumerate()
            .map(|(position, (value, name, category))| State {
                id: id(value),
                name: name.into(),
                position: position as u32,
                category,
            })
            .collect(),
            transitions: [
                (10, "Start", 2, 3),
                (11, "Submit", 3, 4),
                (12, "Accept", 4, 5),
                (13, "Send back", 4, 3),
                (14, "Reopen", 5, 3),
                (15, "Reopen in backlog", 5, 2),
                (16, "Escalate", 4, 5),
            ]
            .into_iter()
            .map(|(value, action, source, destination)| Transition {
                id: id(value),
                action: action.into(),
                source_state_id: id(source),
                destination_state_id: id(destination),
                actors: None,
                requirements: vec![],
            })
            .collect(),
        }
    }

    fn rejects(edit: impl FnOnce(&mut WorkflowDefinition), expected: &str) {
        let mut definition = fixture();
        edit(&mut definition);
        assert!(
            matches!(definition.validate(), Err(DefinitionError::Invalid(message)) if message == expected)
        );
    }

    #[test]
    fn parses_multiple_active_states_rework_and_explicit_reopening() {
        let mut definition = fixture();
        definition.transitions[2].actors = Some(vec![
            ActionActor::User,
            ActionActor::External { name: "ci".into() },
        ]);
        definition.transitions[1].actors = Some(vec![ActionActor::Agent]);
        definition.transitions[2].requirements = vec![
            ArtifactRequirement {
                name: "PR".into(),
                kind: Some(ArtifactKind::PullRequest),
                content_type_prefix: None,
            },
            ArtifactRequirement {
                name: "Checks".into(),
                kind: Some(ArtifactKind::File),
                content_type_prefix: Some("application/json".into()),
            },
            ArtifactRequirement {
                name: "Notes".into(),
                kind: None,
                content_type_prefix: Some("text/".into()),
            },
        ];
        let json = serde_json::to_vec(&definition).unwrap();
        assert_eq!(WorkflowDefinition::parse_json(&json).unwrap(), definition);
        definition.initial_state_id = definition.states[1].id;
        definition.validate().unwrap();
    }

    #[test]
    fn rejects_invalid_initial_and_transition_references() {
        rejects(
            |graph| graph.states.clear(),
            "invalid number of workflow states or transitions",
        );
        for id in [Uuid::from_u128(5), Uuid::from_u128(99)] {
            rejects(
                |graph| graph.initial_state_id = id,
                "initial state must reference a backlog or active state",
            );
        }
        rejects(
            |graph| graph.transitions[0].source_state_id = Uuid::from_u128(99),
            "workflow transition references an unknown state",
        );
        rejects(
            |graph| graph.transitions[0].destination_state_id = Uuid::from_u128(99),
            "workflow transition references an unknown state",
        );
        rejects(
            |graph| graph.transitions[0].destination_state_id = graph.initial_state_id,
            "workflow transition cannot return to its own state",
        );
    }

    #[test]
    fn enforces_identity_and_name_uniqueness_in_their_scopes() {
        rejects(
            |graph| graph.id = Uuid::nil(),
            "invalid workflow identity, revision, or name",
        );
        rejects(
            |graph| graph.states[1].id = graph.states[0].id,
            "invalid or duplicate workflow state ID",
        );
        rejects(
            |graph| graph.states[1].name = graph.states[0].name.clone(),
            "invalid or duplicate workflow state name",
        );
        rejects(
            |graph| graph.transitions[1].id = graph.transitions[0].id,
            "invalid or duplicate workflow transition ID",
        );
        let first = fixture();
        let mut second = graph_with_ids("Delivery", |value| Uuid::from_u128(value + 100));
        assert!(validate_instance_definitions(&[first.clone(), second.clone()]).is_err());
        second.name = "Maintenance".into();
        second.id = first.id;
        assert!(validate_instance_definitions(&[first, second]).is_err());
    }

    #[test]
    fn rejects_a_shared_state_id_across_individually_valid_workflows() {
        let second = graph_with_ids("Maintenance", |value| {
            Uuid::from_u128(if value == 5 { value } else { value + 100 })
        });
        second.validate().unwrap();
        assert!(matches!(
            validate_instance_definitions(&[fixture(), second]),
            Err(DefinitionError::Invalid(
                "duplicate workflow state ID in this instance"
            ))
        ));
    }

    #[test]
    fn rejects_a_shared_transition_id_across_individually_valid_workflows() {
        let mut second = graph_with_ids("Maintenance", |value| Uuid::from_u128(value + 100));
        let first = fixture();
        second.transitions[0].id = first.transitions[0].id;
        second.validate().unwrap();
        assert!(matches!(
            validate_instance_definitions(&[first, second]),
            Err(DefinitionError::Invalid(
                "duplicate workflow transition ID in this instance"
            ))
        ));
    }

    #[test]
    fn accepts_workflows_with_distinct_ids_within_each_record_kind() {
        let first = fixture();
        let mut second = graph_with_ids("Maintenance", |value| Uuid::from_u128(value + 100));
        second.transitions[0].id = first.states[0].id;
        validate_instance_definitions(&[first, second]).unwrap();
    }

    #[test]
    fn action_ambiguity_is_case_insensitive_within_a_source() {
        for (first, second) in [("Accept", "aCCEPT"), ("Édit", "édit")] {
            let edit = |graph: &mut WorkflowDefinition| {
                graph.transitions[2].action = first.into();
                graph.transitions[6].action = second.into();
            };
            rejects(
                edit,
                "invalid or ambiguous action name at this source state",
            );
            let mut graph = fixture();
            edit(&mut graph);
            graph.transitions[6].source_state_id = graph.states[1].id;
            graph.validate().unwrap();
        }
    }

    #[test]
    fn rejects_invalid_actor_and_artifact_constraints() {
        for actors in [
            vec![],
            vec![ActionActor::User, ActionActor::User],
            vec![ActionActor::External { name: "".into() }],
        ] {
            rejects(
                |graph| graph.transitions[0].actors = Some(actors),
                "invalid or duplicate action actor restriction",
            );
        }
        let requirement = ArtifactRequirement {
            name: "Result".into(),
            kind: Some(ArtifactKind::File),
            content_type_prefix: None,
        };
        rejects(
            |graph| {
                graph.transitions[0].requirements = vec![requirement.clone(), requirement.clone()]
            },
            "invalid or duplicate required artifact name",
        );
        rejects(
            |graph| {
                graph.transitions[0].requirements = vec![requirement.clone(); MAX_REQUIREMENTS + 1]
            },
            "too many artifact requirements",
        );
        for (kind, prefix) in [
            (ArtifactKind::Folder, "text/"),
            (ArtifactKind::File, "text /plain"),
            (ArtifactKind::File, "text/*"),
        ] {
            rejects(
                |graph| {
                    graph.transitions[0].requirements = vec![ArtifactRequirement {
                        kind: Some(kind),
                        content_type_prefix: Some(prefix.into()),
                        ..requirement.clone()
                    }]
                },
                "invalid content-type prefix for required artifact",
            );
        }
    }

    #[test]
    fn rejects_oversized_and_unknown_json_before_accepting_a_graph() {
        assert!(matches!(
            WorkflowDefinition::parse_json(&vec![b' '; MAX_DEFINITION_BYTES + 1]),
            Err(DefinitionError::TooLarge)
        ));
        let mut json = serde_json::to_value(fixture()).unwrap();
        json["states"][0]["category"] = serde_json::json!("external_wait");
        assert!(matches!(
            WorkflowDefinition::parse_json(&serde_json::to_vec(&json).unwrap()),
            Err(DefinitionError::Json(_))
        ));
        json = serde_json::to_value(fixture()).unwrap();
        json["transitions"][0]["routing_destination"] = serde_json::json!("ci");
        assert!(matches!(
            WorkflowDefinition::parse_json(&serde_json::to_vec(&json).unwrap()),
            Err(DefinitionError::Json(_))
        ));
        rejects(
            |graph| graph.description = Some("x".repeat(MAX_DESCRIPTION_BYTES + 1)),
            "workflow description exceeds the byte limit",
        );
    }
}
