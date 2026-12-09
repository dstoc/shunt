//! Transport-independent scoped launch context and live journal rules.

pub mod briefing;
use briefing::RunBriefing;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::workflow::valid_id;

pub const PROMPT_BODY_LIMIT: usize = 8 * 1024;
pub const DEFAULT_MAX_INSTRUCTION_BYTES: usize = 8 * 1024;
pub const DEFAULT_MAX_PROMPTS: usize = 64;
pub const SKILL_MAX_FILES: usize = 16;
pub const SKILL_MAX_FILE_BYTES: usize = 64 * 1024;
pub const SKILL_MAX_TOTAL_BYTES: usize = 128 * 1024;
pub const MAX_PATH_BYTES: usize = 240;
pub const DEFAULT_MAX_SKILLS: usize = 32;
pub const DEFAULT_MAX_SKILL_TOTAL_BYTES: usize = 512 * 1024;
pub const REPO_SOURCE_LIMIT: usize = 1024;
pub const REPO_REF_LIMIT: usize = 256;
pub const DEFAULT_MAX_REPOSITORIES: usize = 16;
pub const ENV_NAME_LIMIT: usize = 128;
pub const ENV_VALUE_LIMIT: usize = 4 * 1024;
pub const DEFAULT_MAX_ENV_VARS: usize = 64;
pub const DEFAULT_MAX_ENV_TOTAL_BYTES: usize = 32 * 1024;
pub const DEFAULT_MAX_MATCHED_CANDIDATES: usize = 256;
pub const DEFAULT_MAX_DECODED_PAYLOAD_BYTES: usize = 1024 * 1024;
pub const JOURNAL_ENTRY_LIMIT: usize = 8 * 1024;
pub const JOURNAL_BODY_LIMIT: usize = 64 * 1024;
pub const ACTOR_LIMIT: usize = 128;
pub const NAME_LIMIT: usize = 128;

const RESERVED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ts_rs::TS)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextScope {
    Global,
    GlobalState { state_id: Uuid },
    Project { project_id: String },
    ProjectState { project_id: String, state_id: Uuid },
}

impl ContextScope {
    pub fn precedence_rank(&self) -> u8 {
        match self {
            Self::Global => 0,
            Self::GlobalState { .. } => 1,
            Self::Project { .. } => 2,
            Self::ProjectState { .. } => 3,
        }
    }

    pub fn matches(&self, project_id: &str, state_id: Uuid) -> bool {
        match self {
            Self::Global => true,
            Self::GlobalState { state_id: target } => *target == state_id,
            Self::Project { project_id: target } => target == project_id,
            Self::ProjectState {
                project_id: p,
                state_id: s,
            } => p == project_id && *s == state_id,
        }
    }

    pub fn as_ids(&self) -> (Option<&str>, Option<Uuid>) {
        match self {
            Self::Global => (None, None),
            Self::GlobalState { state_id } => (None, Some(*state_id)),
            Self::Project { project_id } => (Some(project_id.as_str()), None),
            Self::ProjectState {
                project_id,
                state_id,
            } => (Some(project_id.as_str()), Some(*state_id)),
        }
    }

    pub fn from_ids(project_id: Option<String>, state_id: Option<Uuid>) -> Self {
        match (project_id, state_id) {
            (None, None) => Self::Global,
            (None, Some(state_id)) => Self::GlobalState { state_id },
            (Some(project_id), None) => Self::Project { project_id },
            (Some(project_id), Some(state_id)) => Self::ProjectState {
                project_id,
                state_id,
            },
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Global => Ok(()),
            Self::GlobalState { state_id } => validate_state_id(*state_id),
            Self::Project { project_id } => validate_id(project_id, "invalid project ID"),
            Self::ProjectState {
                project_id,
                state_id,
            } => {
                validate_id(project_id, "invalid project ID")?;
                validate_state_id(*state_id)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    Prompt,
    Skill,
    Repository,
    Env,
}

impl ContextKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Skill => "skill",
            Self::Repository => "repository",
            Self::Env => "env",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "prompt" => Some(Self::Prompt),
            "skill" => Some(Self::Skill),
            "repository" => Some(Self::Repository),
            "env" => Some(Self::Env),
            _ => None,
        }
    }
}

fn default_required() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct PromptSpec {
    pub body: String,
    #[serde(default = "default_required")]
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct SkillFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct SkillSpec {
    pub files: Vec<SkillFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct RepositorySpec {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reference: Option<String>,
    pub checkout_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct EnvSpec {
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextPayload {
    Prompt(PromptSpec),
    Skill(SkillSpec),
    Repository(RepositorySpec),
    Env(EnvSpec),
}

impl ContextPayload {
    pub fn kind(&self) -> ContextKind {
        match self {
            Self::Prompt(_) => ContextKind::Prompt,
            Self::Skill(_) => ContextKind::Skill,
            Self::Repository(_) => ContextKind::Repository,
            Self::Env(_) => ContextKind::Env,
        }
    }

    pub fn metadata(&self, name: &str) -> (bool, usize) {
        match self {
            Self::Prompt(spec) => (spec.required, spec.body.len()),
            Self::Skill(spec) => (
                true,
                spec.files
                    .iter()
                    .map(|file| file.path.len() + file.content.len())
                    .sum(),
            ),
            Self::Repository(spec) => (
                true,
                spec.source.len()
                    + spec.reference.as_deref().map_or(0, str::len)
                    + spec.checkout_dir.len(),
            ),
            Self::Env(spec) => (true, name.len() + spec.value.len()),
        }
    }

    pub fn to_storage_json(&self) -> Result<String, serde_json::Error> {
        match self {
            Self::Prompt(spec) => serde_json::to_string(spec),
            Self::Skill(spec) => serde_json::to_string(spec),
            Self::Repository(spec) => serde_json::to_string(spec),
            Self::Env(spec) => serde_json::to_string(spec),
        }
    }

    pub fn from_storage_json(kind: ContextKind, raw: &str) -> Result<Self, serde_json::Error> {
        match kind {
            ContextKind::Prompt => Ok(Self::Prompt(serde_json::from_str(raw)?)),
            ContextKind::Skill => Ok(Self::Skill(serde_json::from_str(raw)?)),
            ContextKind::Repository => Ok(Self::Repository(serde_json::from_str(raw)?)),
            ContextKind::Env => Ok(Self::Env(serde_json::from_str(raw)?)),
        }
    }
}

pub fn canonical_uuid(id: Uuid) -> String {
    id.hyphenated().to_string()
}

pub fn parse_canonical_uuid(value: &str) -> Option<Uuid> {
    let parsed = Uuid::parse_str(value).ok()?;
    (!parsed.is_nil() && value == canonical_uuid(parsed)).then_some(parsed)
}

pub fn validate_uuid(id: Uuid, error: &'static str) -> Result<(), &'static str> {
    if id.is_nil() {
        return Err(error);
    }
    Ok(())
}

pub fn validate_state_id(state_id: Uuid) -> Result<(), &'static str> {
    validate_uuid(state_id, "invalid state ID")
}

pub fn validate_actor(actor: &str) -> Result<(), &'static str> {
    if actor.trim().is_empty()
        || actor != actor.trim()
        || actor.len() > ACTOR_LIMIT
        || actor.chars().any(char::is_control)
    {
        return Err("invalid actor identifier");
    }
    Ok(())
}

pub fn validate_id(id: &str, error: &'static str) -> Result<(), &'static str> {
    if !valid_id(id) {
        return Err(error);
    }
    Ok(())
}

pub fn validate_item_name(kind: ContextKind, name: &str) -> Result<(), &'static str> {
    match kind {
        ContextKind::Prompt => {
            if name.trim().is_empty()
                || name.len() > NAME_LIMIT
                || name.chars().any(char::is_control)
            {
                return Err("invalid prompt name");
            }
            Ok(())
        }
        ContextKind::Skill => validate_id(name, "invalid skill name"),
        ContextKind::Repository => validate_id(name, "invalid repository name"),
        ContextKind::Env => {
            let mut bytes = name.bytes();
            let Some(first) = bytes.next() else {
                return Err("invalid environment variable name");
            };
            if name.len() > ENV_NAME_LIMIT
                || !(first.is_ascii_uppercase() || first == b'_')
                || !bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err("invalid environment variable name");
            }
            if name.starts_with("SHUNT_") || RESERVED_ENV_NAMES.contains(&name) {
                return Err("reserved environment variable name");
            }
            Ok(())
        }
    }
}

pub fn validate_workspace_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.contains('\\')
        || path.contains('=')
        || path.chars().any(char::is_control)
    {
        return Err("invalid workspace path");
    }
    for segment in path.split('/') {
        if segment.is_empty()
            || matches!(segment, "." | "..")
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err("invalid workspace path");
        }
    }
    Ok(())
}

fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return false;
    }
    if let Some(port) = port
        && (port.is_empty()
            || port.len() > 5
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|value| value > 0))
    {
        return false;
    }
    true
}

fn valid_repo_path_segments(path: &str) -> bool {
    let mut count = 0;
    for segment in path.split('/') {
        if segment.is_empty() || matches!(segment, "." | "..") {
            return false;
        }
        count += 1;
    }
    count > 0
}

pub fn validate_repository_source(source: &str) -> Result<(), &'static str> {
    if source.is_empty()
        || source.len() > REPO_SOURCE_LIMIT
        || source.starts_with('-')
        || source.starts_with("ext::")
        || source.starts_with("fd::")
        || source.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("invalid repository source");
    }

    if let Some(rest) = source.strip_prefix("https://") {
        if rest.contains('?') || rest.contains('#') {
            return Err("repository source must not contain query or fragment parameters");
        }
        let Some((host, path)) = rest.split_once('/') else {
            return Err("invalid HTTPS repository source");
        };
        if host.contains('@') || !valid_host(host) || !valid_repo_path_segments(path) {
            return Err("invalid HTTPS repository source");
        }
        return Ok(());
    }

    if let Some(rest) = source.strip_prefix("ssh://") {
        if rest.contains('?') || rest.contains('#') {
            return Err("repository source must not contain query or fragment parameters");
        }
        let Some((authority, path)) = rest.split_once('/') else {
            return Err("invalid SSH repository source");
        };
        let host = match authority.split_once('@') {
            Some((user, host)) => {
                if user.is_empty()
                    || user.starts_with('-')
                    || user.contains(':')
                    || !user
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                {
                    return Err("invalid SSH repository source");
                }
                host
            }
            None => authority,
        };
        if host.contains('@') || !valid_host(host) || !valid_repo_path_segments(path) {
            return Err("invalid SSH repository source");
        }
        return Ok(());
    }

    if source.contains("://") {
        return Err("unsupported repository source scheme");
    }

    if let Some(rest) = source.strip_prefix('/') {
        if !valid_repo_path_segments(rest) {
            return Err("invalid local repository path");
        }
        return Ok(());
    }

    let Some((user_host, path)) = source.split_once(':') else {
        return Err("repository source must be HTTPS, SSH, SCP-like, or an absolute path");
    };
    let Some((user, host)) = user_host.split_once('@') else {
        return Err("repository source must be HTTPS, SSH, SCP-like, or an absolute path");
    };
    if user.is_empty()
        || user.starts_with('-')
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        || host.is_empty()
        || host.starts_with('-')
        || host.contains('/')
        || host.contains('@')
        || host.contains(':')
        || !valid_host(host)
        || path.starts_with('/')
        || path.starts_with('-')
        || path.contains('?')
        || path.contains('#')
        || !valid_repo_path_segments(path)
    {
        return Err("invalid SCP repository source");
    }
    Ok(())
}

pub fn validate_git_ref(reference: &str) -> Result<(), &'static str> {
    if reference.is_empty()
        || reference.len() > REPO_REF_LIMIT
        || reference == "@"
        || reference.starts_with(['-', '/', '.'])
        || reference.ends_with(['/', '.'])
        || reference.ends_with(".lock")
        || reference.contains("/.lock")
        || reference.contains("..")
        || reference.contains("@{")
        || reference.contains("//")
        || reference.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\\' | '~' | '^' | ':' | '?' | '*' | '[')
        })
    {
        return Err("invalid repository reference");
    }
    Ok(())
}

pub fn validate_and_canonicalize_payload(payload: &mut ContextPayload) -> Result<(), &'static str> {
    match payload {
        ContextPayload::Prompt(spec) => {
            if spec.body.contains('\0')
                || spec.body.trim().is_empty()
                || spec.body.len() > PROMPT_BODY_LIMIT
            {
                return Err("prompt body must be nonblank UTF-8 of at most 8192 bytes");
            }
            Ok(())
        }
        ContextPayload::Skill(spec) => {
            if spec.files.is_empty() || spec.files.len() > SKILL_MAX_FILES {
                return Err("skill must contain 1 to 16 files");
            }
            spec.files.sort_by(|a, b| a.path.cmp(&b.path));
            let mut seen = BTreeSet::new();
            let mut total = 0usize;
            for file in &spec.files {
                validate_workspace_path(&file.path)?;
                if !seen.insert(file.path.as_str()) {
                    return Err("duplicate skill file path");
                }
                if file
                    .path
                    .match_indices('/')
                    .any(|(idx, _)| seen.contains(&file.path[..idx]))
                {
                    return Err("skill file and directory paths collide");
                }
                if file.content.contains('\0') || file.content.len() > SKILL_MAX_FILE_BYTES {
                    return Err("invalid skill file content");
                }
                total = total
                    .checked_add(file.path.len() + file.content.len())
                    .filter(|&sum| sum <= SKILL_MAX_TOTAL_BYTES)
                    .ok_or("skill exceeds total byte limit")?;
            }
            Ok(())
        }
        ContextPayload::Repository(spec) => {
            validate_repository_source(&spec.source)?;
            if let Some(reference) = &spec.reference {
                validate_git_ref(reference)?;
            }
            validate_workspace_path(&spec.checkout_dir)?;
            Ok(())
        }
        ContextPayload::Env(spec) => {
            if spec.value.contains('\0') || spec.value.len() > ENV_VALUE_LIMIT {
                return Err("environment value exceeds limit or contains NUL");
            }
            Ok(())
        }
    }
}

pub fn validate_journal_entry(entry: &str) -> Result<(), &'static str> {
    if entry.contains('\0') || entry.trim().is_empty() || entry.len() > JOURNAL_ENTRY_LIMIT {
        return Err("expected nonblank journal entry of at most 8192 bytes");
    }
    Ok(())
}

pub fn validate_journal_rewrite_body(body: &str, base_version: i64) -> Result<(), &'static str> {
    if body.contains('\0') || body.len() > JOURNAL_BODY_LIMIT {
        return Err("journal body exceeds 65536 bytes or contains NUL");
    }
    if base_version == 0 && body.trim().is_empty() {
        return Err("initial journal rewrite requires nonblank text");
    }
    if base_version > 0 && !body.is_empty() && body.trim().is_empty() {
        return Err("journal rewrite body must be empty or nonblank");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ContextSource {
    pub item_id: Uuid,
    pub revision: i64,
    pub activity_sequence: i64,
    pub scope: ContextScope,
    pub position: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextItemMetadata {
    pub kind: ContextKind,
    pub name: String,
    pub source: ContextSource,
    pub required: bool,
    pub content_bytes: usize,
    pub payload_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextItemSnapshot {
    pub name: String,
    pub source: ContextSource,
    pub payload: ContextPayload,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchBounds {
    pub max_matched_candidates: usize,
    pub max_prompts: usize,
    pub max_instruction_bytes: usize,
    pub max_skills: usize,
    pub max_skill_total_bytes: usize,
    pub max_repositories: usize,
    pub max_env_vars: usize,
    pub max_env_total_bytes: usize,
    pub max_decoded_payload_bytes: usize,
}

impl Default for LaunchBounds {
    fn default() -> Self {
        Self {
            max_matched_candidates: DEFAULT_MAX_MATCHED_CANDIDATES,
            max_prompts: DEFAULT_MAX_PROMPTS,
            max_instruction_bytes: DEFAULT_MAX_INSTRUCTION_BYTES,
            max_skills: DEFAULT_MAX_SKILLS,
            max_skill_total_bytes: DEFAULT_MAX_SKILL_TOTAL_BYTES,
            max_repositories: DEFAULT_MAX_REPOSITORIES,
            max_env_vars: DEFAULT_MAX_ENV_VARS,
            max_env_total_bytes: DEFAULT_MAX_ENV_TOTAL_BYTES,
            max_decoded_payload_bytes: DEFAULT_MAX_DECODED_PAYLOAD_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum OmissionReason {
    InstructionBudgetExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct OmittedPrompt {
    pub name: String,
    pub source: ContextSource,
    pub bytes: usize,
    pub reason: OmissionReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(untagged)]
pub enum PromptSource {
    Item(ContextSource),
    Builtin {
        builtin: briefing::BuiltinPrompt,
        revision: u32,
        scope: ContextScope,
        position: i64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ResolvedPrompt {
    pub name: String,
    pub source: PromptSource,
    pub required: bool,
    pub bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ResolvedSkill {
    pub name: String,
    pub source: ContextSource,
    pub files: Vec<SkillFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ResolvedRepository {
    pub name: String,
    pub source: ContextSource,
    pub repository: RepositorySpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ResolvedEnv {
    pub name: String,
    pub source: ContextSource,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
pub struct ResolvedLaunchContext {
    pub project_id: String,
    pub state_id: Uuid,
    pub activity_sequence: i64,
    pub instructions: String,
    pub prompts: Vec<ResolvedPrompt>,
    pub omitted_prompts: Vec<OmittedPrompt>,
    pub skills: Vec<ResolvedSkill>,
    pub repositories: Vec<ResolvedRepository>,
    pub env: Vec<ResolvedEnv>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum LaunchContextHold {
    RequiredInstructionsExceedBound {
        limit_bytes: usize,
        required_bytes: usize,
    },
    RepositoryDestinationConflict {
        checkout_dir: String,
        conflicting_dir: String,
    },
    LaunchInputExceedsBound {
        detail: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchContextOutcome {
    Resolved(ResolvedLaunchContext),
    Held(LaunchContextHold),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextResolutionPlan {
    briefing: Option<RunBriefing>,
    pub included_prompts: Vec<ContextItemMetadata>,
    pub omitted_prompts: Vec<OmittedPrompt>,
    pub skills: Vec<ContextItemMetadata>,
    pub repositories: Vec<ContextItemMetadata>,
    pub env: Vec<ContextItemMetadata>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextPlanOutcome {
    Planned(ContextResolutionPlan),
    Held(LaunchContextHold),
}

pub fn plan_context_resolution(
    project_id: &str,
    state_id: Uuid,
    activity_sequence: i64,
    candidates: &[ContextItemMetadata],
    briefing: Option<RunBriefing>,
    bounds: &LaunchBounds,
) -> Result<ContextPlanOutcome, &'static str> {
    validate_id(project_id, "invalid project ID")?;
    validate_state_id(state_id)?;
    if activity_sequence < 0 {
        return Err("invalid activity sequence cutoff");
    }

    let mut ordered: Vec<&ContextItemMetadata> = candidates
        .iter()
        .filter(|candidate| candidate.source.scope.matches(project_id, state_id))
        .collect();
    if ordered.len() > bounds.max_matched_candidates {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "matching context items exceed launch candidate limit".into(),
            },
        ));
    }
    ordered.sort_by_key(|candidate| {
        (
            candidate.source.scope.precedence_rank(),
            candidate.source.position,
            candidate.source.item_id,
        )
    });

    let mut required_bytes = briefing.as_ref().map_or(0, |prompt| prompt.body.len());
    let mut required_prompt_count = usize::from(briefing.is_some());
    let mut prompt_candidates = Vec::new();
    let mut skills_map: BTreeMap<&str, &ContextItemMetadata> = BTreeMap::new();
    let mut repos_map: BTreeMap<&str, &ContextItemMetadata> = BTreeMap::new();
    let mut env_map: BTreeMap<&str, &ContextItemMetadata> = BTreeMap::new();

    for candidate in ordered {
        match candidate.kind {
            ContextKind::Prompt => {
                if candidate.required {
                    let sep = if required_prompt_count == 0 { 0 } else { 2 };
                    required_bytes = required_bytes
                        .checked_add(sep + candidate.content_bytes)
                        .ok_or("instruction byte count overflow")?;
                    required_prompt_count += 1;
                }
                prompt_candidates.push(candidate);
            }
            ContextKind::Skill => {
                skills_map.insert(candidate.name.as_str(), candidate);
            }
            ContextKind::Repository => {
                repos_map.insert(candidate.name.as_str(), candidate);
            }
            ContextKind::Env => {
                env_map.insert(candidate.name.as_str(), candidate);
            }
        }
    }

    if required_bytes > bounds.max_instruction_bytes {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::RequiredInstructionsExceedBound {
                limit_bytes: bounds.max_instruction_bytes,
                required_bytes,
            },
        ));
    }
    if required_prompt_count > bounds.max_prompts {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "required prompts exceed launch count limit".into(),
            },
        ));
    }

    let mut running_bytes = required_bytes;
    let mut running_prompt_count = required_prompt_count;
    let mut included_prompts = Vec::with_capacity(prompt_candidates.len());
    let mut omitted_prompts = Vec::new();
    for candidate in prompt_candidates {
        if candidate.required {
            included_prompts.push(candidate.clone());
            continue;
        }
        let sep = if running_prompt_count == 0 { 0 } else { 2 };
        let added = sep + candidate.content_bytes;
        if running_prompt_count < bounds.max_prompts
            && running_bytes.saturating_add(added) <= bounds.max_instruction_bytes
        {
            running_bytes += added;
            running_prompt_count += 1;
            included_prompts.push(candidate.clone());
        } else {
            omitted_prompts.push(OmittedPrompt {
                name: candidate.name.clone(),
                source: candidate.source.clone(),
                bytes: candidate.content_bytes,
                reason: OmissionReason::InstructionBudgetExceeded,
            });
        }
    }

    if skills_map.len() > bounds.max_skills {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved skills exceed launch count limit".into(),
            },
        ));
    }
    let mut skill_total_bytes = 0usize;
    let mut skills = Vec::with_capacity(skills_map.len());
    for (_, meta) in skills_map {
        skill_total_bytes = skill_total_bytes
            .checked_add(meta.content_bytes)
            .ok_or("skill byte count overflow")?;
        skills.push(meta.clone());
    }
    if skill_total_bytes > bounds.max_skill_total_bytes {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved skills exceed launch byte limit".into(),
            },
        ));
    }

    if repos_map.len() > bounds.max_repositories {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved repositories exceed launch count limit".into(),
            },
        ));
    }
    let repositories: Vec<ContextItemMetadata> = repos_map.into_values().cloned().collect();

    if env_map.len() > bounds.max_env_vars {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved environment settings exceed launch count limit".into(),
            },
        ));
    }
    let mut env_total_bytes = 0usize;
    let mut env = Vec::with_capacity(env_map.len());
    for (_, meta) in env_map {
        env_total_bytes = env_total_bytes
            .checked_add(meta.content_bytes)
            .ok_or("environment byte count overflow")?;
        env.push(meta.clone());
    }
    if env_total_bytes > bounds.max_env_total_bytes {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved environment settings exceed launch byte limit".into(),
            },
        ));
    }

    let mut total_payload_bytes = 0usize;
    for meta in included_prompts
        .iter()
        .chain(skills.iter())
        .chain(repositories.iter())
        .chain(env.iter())
    {
        total_payload_bytes = total_payload_bytes
            .checked_add(meta.payload_bytes)
            .ok_or("decoded payload byte count overflow")?;
    }
    if total_payload_bytes > bounds.max_decoded_payload_bytes {
        return Ok(ContextPlanOutcome::Held(
            LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved payloads exceed launch decode byte limit".into(),
            },
        ));
    }

    Ok(ContextPlanOutcome::Planned(ContextResolutionPlan {
        briefing,
        included_prompts,
        omitted_prompts,
        skills,
        repositories,
        env,
    }))
}

pub fn assemble_resolved_context(
    project_id: &str,
    state_id: Uuid,
    activity_sequence: i64,
    plan: ContextResolutionPlan,
    payloads: &BTreeMap<(Uuid, i64), ContextPayload>,
    bounds: &LaunchBounds,
) -> Result<LaunchContextOutcome, &'static str> {
    validate_id(project_id, "invalid project ID")?;
    validate_state_id(state_id)?;
    if activity_sequence < 0 {
        return Err("invalid activity sequence cutoff");
    }

    let boundary = plan.included_prompts.partition_point(|meta| {
        meta.source.scope == ContextScope::Global && meta.source.position < 0
    });
    let mut ordered =
        Vec::with_capacity(plan.included_prompts.len() + usize::from(plan.briefing.is_some()));
    for meta in plan.included_prompts {
        let Some(ContextPayload::Prompt(spec)) =
            payloads.get(&(meta.source.item_id, meta.source.revision))
        else {
            return Err("missing or mismatched prompt payload");
        };
        if spec.required != meta.required || spec.body.len() != meta.content_bytes {
            return Err("stored prompt metadata mismatch");
        }
        ordered.push((
            spec.body.as_str(),
            ResolvedPrompt {
                name: meta.name,
                source: PromptSource::Item(meta.source),
                required: spec.required,
                bytes: spec.body.len(),
            },
        ));
    }
    if let Some(ref briefing) = plan.briefing {
        ordered.insert(boundary, (briefing.body.as_str(), briefing.metadata()));
    }
    let (bodies, prompts): (Vec<_>, Vec<_>) = ordered.into_iter().unzip();
    let instructions = bodies.join("\n\n");
    if instructions.len() > bounds.max_instruction_bytes {
        return Ok(LaunchContextOutcome::Held(
            LaunchContextHold::RequiredInstructionsExceedBound {
                limit_bytes: bounds.max_instruction_bytes,
                required_bytes: instructions.len(),
            },
        ));
    }

    let mut skills = Vec::with_capacity(plan.skills.len());
    for meta in plan.skills {
        let Some(payload @ ContextPayload::Skill(spec)) =
            payloads.get(&(meta.source.item_id, meta.source.revision))
        else {
            return Err("missing or mismatched skill payload");
        };
        if payload.metadata(&meta.name) != (meta.required, meta.content_bytes) {
            return Err("stored skill metadata mismatch");
        }
        skills.push(ResolvedSkill {
            name: meta.name,
            source: meta.source,
            files: spec.files.clone(),
        });
    }

    let mut repositories = Vec::with_capacity(plan.repositories.len());
    for meta in plan.repositories {
        let Some(payload @ ContextPayload::Repository(spec)) =
            payloads.get(&(meta.source.item_id, meta.source.revision))
        else {
            return Err("missing or mismatched repository payload");
        };
        if payload.metadata(&meta.name) != (meta.required, meta.content_bytes) {
            return Err("stored repository metadata mismatch");
        }
        repositories.push(ResolvedRepository {
            name: meta.name,
            source: meta.source,
            repository: spec.clone(),
        });
    }

    let mut repo_dirs: Vec<&str> = repositories
        .iter()
        .map(|entry| entry.repository.checkout_dir.as_str())
        .collect();
    repo_dirs.sort_unstable();
    let mut seen_dirs = BTreeSet::new();
    for dir in repo_dirs {
        if !seen_dirs.insert(dir) {
            return Ok(LaunchContextOutcome::Held(
                LaunchContextHold::RepositoryDestinationConflict {
                    checkout_dir: dir.to_owned(),
                    conflicting_dir: dir.to_owned(),
                },
            ));
        }
        if let Some(parent_end) = dir
            .match_indices('/')
            .map(|(idx, _)| idx)
            .find(|&idx| seen_dirs.contains(&dir[..idx]))
        {
            return Ok(LaunchContextOutcome::Held(
                LaunchContextHold::RepositoryDestinationConflict {
                    checkout_dir: dir[..parent_end].to_owned(),
                    conflicting_dir: dir.to_owned(),
                },
            ));
        }
    }

    let mut env = Vec::with_capacity(plan.env.len());
    for meta in plan.env {
        let Some(payload @ ContextPayload::Env(spec)) =
            payloads.get(&(meta.source.item_id, meta.source.revision))
        else {
            return Err("missing or mismatched environment payload");
        };
        if payload.metadata(&meta.name) != (meta.required, meta.content_bytes) {
            return Err("stored environment metadata mismatch");
        }
        env.push(ResolvedEnv {
            name: meta.name,
            source: meta.source,
            value: spec.value.clone(),
        });
    }

    Ok(LaunchContextOutcome::Resolved(ResolvedLaunchContext {
        project_id: project_id.to_owned(),
        state_id,
        activity_sequence,
        instructions,
        prompts,
        omitted_prompts: plan.omitted_prompts,
        skills,
        repositories,
        env,
    }))
}

pub fn resolve_context(
    project_id: &str,
    state_id: Uuid,
    activity_sequence: i64,
    candidates: &[ContextItemSnapshot],
    bounds: &LaunchBounds,
) -> Result<LaunchContextOutcome, &'static str> {
    let mut metadata = Vec::with_capacity(candidates.len());
    let mut payloads = BTreeMap::new();
    for candidate in candidates {
        let (required, content_bytes) = candidate.payload.metadata(&candidate.name);
        let payload_bytes = candidate
            .payload
            .to_storage_json()
            .map_or(content_bytes, |json| json.len());
        metadata.push(ContextItemMetadata {
            kind: candidate.payload.kind(),
            name: candidate.name.clone(),
            source: candidate.source.clone(),
            required,
            content_bytes,
            payload_bytes,
        });
        payloads.insert(
            (candidate.source.item_id, candidate.source.revision),
            candidate.payload.clone(),
        );
    }

    match plan_context_resolution(
        project_id,
        state_id,
        activity_sequence,
        &metadata,
        None,
        bounds,
    )? {
        ContextPlanOutcome::Held(hold) => Ok(LaunchContextOutcome::Held(hold)),
        ContextPlanOutcome::Planned(plan) => assemble_resolved_context(
            project_id,
            state_id,
            activity_sequence,
            plan,
            &payloads,
            bounds,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::{State, StateCategory};

    fn source(item_id: u128, revision: i64, scope: ContextScope, position: i64) -> ContextSource {
        ContextSource {
            item_id: Uuid::from_u128(item_id),
            revision,
            activity_sequence: revision * 10,
            scope,
            position,
        }
    }

    #[test]
    fn scope_precedence_and_within_scope_determinism_govern_concatenation_and_replacement() {
        let project = "project-alpha";
        let state = State {
            id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            name: "Implement".into(),
            position: 1,
            category: StateCategory::Active,
        };
        let other_state = Uuid::from_u128(0x9999_2222_3333_4444_5555_6666_7777_8888);

        let candidates = vec![
            // Deliberately out of precedence order, plus non-matching scopes.
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(
                    10,
                    2,
                    ContextScope::ProjectState {
                        project_id: project.into(),
                        state_id: state.id,
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "project-state prompt".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(
                    9,
                    1,
                    ContextScope::ProjectState {
                        project_id: "other-project".into(),
                        state_id: state.id,
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "unrelated project-state".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(
                    8,
                    3,
                    ContextScope::GlobalState {
                        state_id: other_state,
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "unrelated state".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(
                    7,
                    1,
                    ContextScope::Project {
                        project_id: project.into(),
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "project prompt".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(6, 1, ContextScope::GlobalState { state_id: state.id }, 0),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "global-state prompt".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(5, 1, ContextScope::Global, 5),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "global second".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(4, 1, ContextScope::Global, 1),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "global first".into(),
                    required: true,
                }),
            },
            // Tie on (scope, position) broken by item_id.
            ContextItemSnapshot {
                name: "shared".into(),
                source: source(20, 1, ContextScope::Global, 1),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "global tie-high".into(),
                    required: true,
                }),
            },
            // Whole-value replacements across scopes and within scope.
            ContextItemSnapshot {
                name: "lint".into(),
                source: source(30, 1, ContextScope::Global, 0),
                payload: ContextPayload::Skill(SkillSpec {
                    files: vec![
                        SkillFile {
                            path: "SKILL.md".into(),
                            content: "global".into(),
                        },
                        SkillFile {
                            path: "extra.sh".into(),
                            content: "kept-only-if-not-replaced".into(),
                        },
                    ],
                }),
            },
            ContextItemSnapshot {
                name: "lint".into(),
                source: source(
                    31,
                    4,
                    ContextScope::Project {
                        project_id: project.into(),
                    },
                    0,
                ),
                payload: ContextPayload::Skill(SkillSpec {
                    files: vec![SkillFile {
                        path: "SKILL.md".into(),
                        content: "project".into(),
                    }],
                }),
            },
            ContextItemSnapshot {
                name: "upstream".into(),
                source: source(40, 1, ContextScope::Global, 0),
                payload: ContextPayload::Repository(RepositorySpec {
                    source: "https://github.com/dstoc/old.git".into(),
                    reference: Some("main".into()),
                    checkout_dir: "deps/old".into(),
                }),
            },
            ContextItemSnapshot {
                name: "upstream".into(),
                source: source(41, 2, ContextScope::GlobalState { state_id: state.id }, 0),
                payload: ContextPayload::Repository(RepositorySpec {
                    source: "https://github.com/dstoc/new.git".into(),
                    reference: None,
                    checkout_dir: "deps/new".into(),
                }),
            },
            ContextItemSnapshot {
                name: "LOG_LEVEL".into(),
                source: source(50, 1, ContextScope::Global, 1),
                payload: ContextPayload::Env(EnvSpec {
                    value: "info".into(),
                }),
            },
            ContextItemSnapshot {
                name: "LOG_LEVEL".into(),
                source: source(51, 2, ContextScope::Global, 2),
                payload: ContextPayload::Env(EnvSpec {
                    value: "debug".into(),
                }),
            },
        ];

        let outcome =
            resolve_context(project, state.id, 99, &candidates, &LaunchBounds::default()).unwrap();
        let LaunchContextOutcome::Resolved(resolved) = outcome else {
            panic!("expected resolved launch context");
        };

        assert_eq!(resolved.state_id, state.id);
        assert_eq!(
            resolved.instructions,
            "global first\n\nglobal tie-high\n\nglobal second\n\nglobal-state prompt\n\nproject prompt\n\nproject-state prompt"
        );
        assert_eq!(
            resolved
                .prompts
                .iter()
                .filter_map(|p| match &p.source {
                    PromptSource::Item(s) => Some((s.item_id.as_u128(), s.revision)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![(4, 1), (20, 1), (5, 1), (6, 1), (7, 1), (10, 2)]
        );
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].source.item_id, Uuid::from_u128(31));
        assert_eq!(resolved.skills[0].source.revision, 4);
        assert_eq!(
            resolved.skills[0].files,
            vec![SkillFile {
                path: "SKILL.md".into(),
                content: "project".into(),
            }]
        );
        assert_eq!(resolved.repositories.len(), 1);
        assert_eq!(resolved.repositories[0].source.item_id, Uuid::from_u128(41));
        assert_eq!(
            resolved.repositories[0].repository,
            RepositorySpec {
                source: "https://github.com/dstoc/new.git".into(),
                reference: None,
                checkout_dir: "deps/new".into(),
            }
        );
        assert_eq!(resolved.env.len(), 1);
        assert_eq!(resolved.env[0].source.item_id, Uuid::from_u128(51));
        assert_eq!(resolved.env[0].value, "debug");
    }

    #[test]
    fn alternate_uuid_spellings_cannot_create_separate_scopes_and_nil_is_rejected() {
        let lower = "aabbccdd-3333-4444-5555-66667777eeff";
        let upper = lower.to_ascii_uppercase();
        assert_ne!(lower, upper);
        let simple = "aabbccdd33334444555566667777eeff";
        let braced = "{aabbccdd-3333-4444-5555-66667777eeff}";
        let urn = "urn:uuid:aabbccdd-3333-4444-5555-66667777eeff";

        let expected = ContextScope::ProjectState {
            project_id: "project-shunt".into(),
            state_id: Uuid::parse_str(lower).unwrap(),
        };
        for spelling in [lower, upper.as_str(), simple, braced, urn] {
            let scope: ContextScope = serde_json::from_value(serde_json::json!({
                "scope": "project_state",
                "project_id": "project-shunt",
                "state_id": spelling,
            }))
            .unwrap();
            assert_eq!(scope, expected);
            assert!(scope.validate().is_ok());
            assert_eq!(canonical_uuid(scope.as_ids().1.unwrap()), lower);
        }

        // Only the exact canonical lowercase hyphenated form passes storage UUID validation.
        assert!(parse_canonical_uuid(lower).is_some());
        for non_canonical in [
            upper.as_str(),
            simple,
            braced,
            urn,
            &Uuid::nil().to_string(),
        ] {
            assert!(
                parse_canonical_uuid(non_canonical).is_none(),
                "{non_canonical}"
            );
        }

        assert!(
            ContextScope::GlobalState {
                state_id: Uuid::nil(),
            }
            .validate()
            .is_err()
        );
        assert!(
            ContextScope::ProjectState {
                project_id: "project-shunt".into(),
                state_id: Uuid::nil(),
            }
            .validate()
            .is_err()
        );
        assert!(
            resolve_context(
                "project-shunt",
                Uuid::nil(),
                1,
                &[],
                &LaunchBounds::default(),
            )
            .is_err()
        );
    }

    #[test]
    fn plan_context_resolution_enforces_bounds_before_decoding_and_never_drops_required_context() {
        let state_id = Uuid::from_u128(1);
        let mk_meta = |id: u128,
                       kind: ContextKind,
                       name: &str,
                       scope: ContextScope,
                       required: bool,
                       content_bytes: usize,
                       payload_bytes: usize| {
            ContextItemMetadata {
                kind,
                name: name.into(),
                source: source(id, 1, scope, id as i64),
                required,
                content_bytes,
                payload_bytes,
            }
        };

        // 1. Candidate count exceeded holds clearly before resolving/decoding.
        let too_many = [
            mk_meta(
                1,
                ContextKind::Prompt,
                "p1",
                ContextScope::Global,
                true,
                10,
                30,
            ),
            mk_meta(
                2,
                ContextKind::Prompt,
                "p2",
                ContextScope::Global,
                true,
                10,
                30,
            ),
        ];
        let tight_candidates = LaunchBounds {
            max_matched_candidates: 1,
            ..LaunchBounds::default()
        };
        assert_eq!(
            plan_context_resolution("p1", state_id, 1, &too_many, None, &tight_candidates).unwrap(),
            ContextPlanOutcome::Held(LaunchContextHold::LaunchInputExceedsBound {
                detail: "matching context items exceed launch candidate limit".into(),
            })
        );

        // 2. Required prompts exceeding max_prompts hold instead of silently dropping required context.
        let tight_prompts = LaunchBounds {
            max_prompts: 1,
            ..LaunchBounds::default()
        };
        assert_eq!(
            plan_context_resolution("p1", state_id, 1, &too_many, None, &tight_prompts).unwrap(),
            ContextPlanOutcome::Held(LaunchContextHold::LaunchInputExceedsBound {
                detail: "required prompts exceed launch count limit".into(),
            })
        );

        // 3. Giant overridden global skill does not trigger decode/byte hold when project overrides it.
        let overridden_skills = [
            mk_meta(
                1,
                ContextKind::Skill,
                "lint",
                ContextScope::Global,
                true,
                64_000,
                65_000,
            ),
            mk_meta(
                2,
                ContextKind::Skill,
                "lint",
                ContextScope::Project {
                    project_id: "p1".into(),
                },
                true,
                120,
                150,
            ),
        ];
        let tight_skill_bytes = LaunchBounds {
            max_skill_total_bytes: 512,
            max_decoded_payload_bytes: 512,
            ..LaunchBounds::default()
        };
        let ContextPlanOutcome::Planned(plan) = plan_context_resolution(
            "p1",
            state_id,
            1,
            &overridden_skills,
            None,
            &tight_skill_bytes,
        )
        .unwrap() else {
            panic!("expected winning small skill to pass plan bounds");
        };
        assert_eq!(plan.skills.len(), 1);
        assert_eq!(plan.skills[0].source.item_id, Uuid::from_u128(2));

        // 4. Total decoded payload byte budget holds before loading payloads.
        let payload_over = LaunchBounds {
            max_decoded_payload_bytes: 100,
            ..LaunchBounds::default()
        };
        assert_eq!(
            plan_context_resolution("p1", state_id, 1, &overridden_skills, None, &payload_over)
                .unwrap(),
            ContextPlanOutcome::Held(LaunchContextHold::LaunchInputExceedsBound {
                detail: "resolved payloads exceed launch decode byte limit".into(),
            })
        );
    }

    #[test]
    fn required_instructions_hold_launch_while_optional_prompts_omit_with_report() {
        let state_id = Uuid::from_u128(0xAA);
        let candidates = vec![
            ContextItemSnapshot {
                name: "note".into(),
                source: source(5, 1, ContextScope::Global, -1),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "note".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "req".into(),
                source: source(1, 1, ContextScope::Global, 0),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "12345".into(),
                    required: true,
                }),
            },
            ContextItemSnapshot {
                name: "opt-fits".into(),
                source: source(2, 1, ContextScope::Global, 1),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "abcd".into(),
                    required: false,
                }),
            },
            ContextItemSnapshot {
                name: "opt-over".into(),
                source: source(
                    3,
                    2,
                    ContextScope::Project {
                        project_id: "p1".into(),
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "too-long".into(),
                    required: false,
                }),
            },
            ContextItemSnapshot {
                name: "opt-small-after".into(),
                source: source(
                    4,
                    1,
                    ContextScope::ProjectState {
                        project_id: "p1".into(),
                        state_id,
                    },
                    0,
                ),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "xy".into(),
                    required: false,
                }),
            },
        ];

        // "note" (4) + "\n\n" (2) + "12345" (5) = 11 bytes required.
        let tight = LaunchBounds {
            max_instruction_bytes: 10,
            ..LaunchBounds::default()
        };
        assert_eq!(
            resolve_context("p1", state_id, 1, &candidates, &tight).unwrap(),
            LaunchContextOutcome::Held(LaunchContextHold::RequiredInstructionsExceedBound {
                limit_bytes: 10,
                required_bytes: 11,
            })
        );

        // 21 bytes allows note (4) + req (2+5) + opt-fits (2+4) + opt-small-after (2+2) = 21,
        // while omitting opt-over (would make 27).
        let fitted = LaunchBounds {
            max_instruction_bytes: 21,
            ..LaunchBounds::default()
        };
        let LaunchContextOutcome::Resolved(resolved) =
            resolve_context("p1", state_id, 1, &candidates, &fitted).unwrap()
        else {
            panic!("expected resolved");
        };
        assert_eq!(resolved.instructions, "note\n\n12345\n\nabcd\n\nxy");
        assert_eq!(resolved.prompts.len(), 4);
        assert_eq!(resolved.omitted_prompts.len(), 1);
        assert_eq!(resolved.omitted_prompts[0].name, "opt-over");
        assert_eq!(
            resolved.omitted_prompts[0].reason,
            OmissionReason::InstructionBudgetExceeded
        );
    }

    #[test]
    fn surviving_repository_checkout_conflicts_hold_launch_including_dash_sorted_siblings() {
        let state_id = Uuid::from_u128(0xBB);
        let candidates = vec![
            ContextItemSnapshot {
                name: "a".into(),
                source: source(1, 1, ContextScope::Global, 0),
                payload: ContextPayload::Repository(RepositorySpec {
                    source: "https://github.com/dstoc/a.git".into(),
                    reference: None,
                    checkout_dir: "deps".into(),
                }),
            },
            ContextItemSnapshot {
                name: "b".into(),
                source: source(2, 1, ContextScope::Global, 1),
                payload: ContextPayload::Repository(RepositorySpec {
                    source: "https://github.com/dstoc/b.git".into(),
                    reference: None,
                    // '-' sorts between "deps" and "deps/sub" in ASCII.
                    checkout_dir: "deps-extra".into(),
                }),
            },
            ContextItemSnapshot {
                name: "c".into(),
                source: source(3, 1, ContextScope::Global, 2),
                payload: ContextPayload::Repository(RepositorySpec {
                    source: "https://github.com/dstoc/c.git".into(),
                    reference: None,
                    checkout_dir: "deps/sub".into(),
                }),
            },
        ];
        assert_eq!(
            resolve_context("p1", state_id, 1, &candidates, &LaunchBounds::default()).unwrap(),
            LaunchContextOutcome::Held(LaunchContextHold::RepositoryDestinationConflict {
                checkout_dir: "deps".into(),
                conflicting_dir: "deps/sub".into(),
            })
        );

        // Overriding "c" at project scope resolves the conflict.
        let mut resolved_candidates = candidates;
        resolved_candidates.push(ContextItemSnapshot {
            name: "c".into(),
            source: source(
                4,
                1,
                ContextScope::Project {
                    project_id: "p1".into(),
                },
                0,
            ),
            payload: ContextPayload::Repository(RepositorySpec {
                source: "https://github.com/dstoc/c.git".into(),
                reference: None,
                checkout_dir: "other/sub".into(),
            }),
        });
        assert!(matches!(
            resolve_context(
                "p1",
                state_id,
                1,
                &resolved_candidates,
                &LaunchBounds::default()
            )
            .unwrap(),
            LaunchContextOutcome::Resolved(_)
        ));
    }

    #[test]
    fn validation_rejects_unsafe_paths_repo_sources_env_vars_and_secret_fields() {
        for bad_path in [
            "",
            "/abs",
            "trailing/",
            "a//b",
            ".",
            "..",
            "a/../b",
            "a\\b",
            "a=b",
            "bad space",
            "bad\0nul",
        ] {
            assert!(validate_workspace_path(bad_path).is_err(), "{bad_path}");
        }
        assert!(validate_workspace_path("skills/SKILL.md").is_ok());

        for bad_source in [
            "",
            "-oProxyCommand=evil",
            "http://github.com/dstoc/shunt.git",
            "file:///tmp/repo",
            "ext::sh -c evil",
            "fd::1",
            "relative/repo",
            "https://user:pass@github.com/dstoc/shunt.git",
            "https://user@github.com/dstoc/shunt.git",
            "https://github.com/dstoc/../secret.git",
            "https://github.com/dstoc/shunt.git?token=x",
            "ssh://git:pass@github.com/dstoc/shunt.git",
            "git@github.com:/abs/path.git",
            "/tmp/../etc",
            "/",
        ] {
            assert!(
                validate_repository_source(bad_source).is_err(),
                "{bad_source}"
            );
        }
        for good_source in [
            "https://github.com/dstoc/shunt.git",
            "https://git.example.com:8443/team/repo",
            "ssh://git@github.com/dstoc/shunt.git",
            "ssh://git.example.com:2222/team/repo.git",
            "git@github.com:dstoc/shunt.git",
            "/var/lib/shunt/repos/shunt.git",
        ] {
            assert!(
                validate_repository_source(good_source).is_ok(),
                "{good_source}"
            );
        }

        for bad_ref in [
            "",
            "-branch",
            "/branch",
            ".branch",
            "branch/",
            "branch.",
            "branch.lock",
            "refs/heads/a..b",
            "main@{1}",
            "a//b",
            "a\\b",
            "a b",
            "@",
        ] {
            assert!(validate_git_ref(bad_ref).is_err(), "{bad_ref}");
        }
        assert!(validate_git_ref("refs/heads/main").is_ok());

        for bad_env in [
            "",
            "lower",
            "1BAD",
            "A-B",
            "SHUNT_RUN_KEY",
            "PATH",
            "LD_PRELOAD",
            "GIT_SSH_COMMAND",
        ] {
            assert!(
                validate_item_name(ContextKind::Env, bad_env).is_err(),
                "{bad_env}"
            );
        }
        assert!(validate_item_name(ContextKind::Env, "RUST_LOG").is_ok());

        for bad_actor in ["", "   ", " user", "user ", "bad\nactor"] {
            assert!(validate_actor(bad_actor).is_err(), "{bad_actor:?}");
        }
        assert!(validate_actor("user").is_ok());

        assert!(
            serde_json::from_str::<ContextPayload>(r#"{"kind":"env","value":"x","secret":true}"#)
                .is_err()
        );

        let mut skill = ContextPayload::Skill(SkillSpec {
            files: vec![
                SkillFile {
                    path: "dir/sub.txt".into(),
                    content: "sub".into(),
                },
                SkillFile {
                    path: "dir".into(),
                    content: "file".into(),
                },
            ],
        });
        assert!(validate_and_canonicalize_payload(&mut skill).is_err());

        let mut valid_skill = ContextPayload::Skill(SkillSpec {
            files: vec![
                SkillFile {
                    path: "b.txt".into(),
                    content: "two".into(),
                },
                SkillFile {
                    path: "a.txt".into(),
                    content: "one".into(),
                },
            ],
        });
        validate_and_canonicalize_payload(&mut valid_skill).unwrap();
        let ContextPayload::Skill(sorted) = valid_skill else {
            unreachable!();
        };
        assert_eq!(sorted.files[0].path, "a.txt");
        assert_eq!(sorted.files[1].path, "b.txt");
    }

    #[test]
    fn builtin_briefing_does_not_count_as_a_stored_candidate() {
        let state_id = Uuid::from_u128(1);
        let bounds = LaunchBounds::default();
        let metadata: Vec<_> = (1..=bounds.max_matched_candidates)
            .map(|id| ContextItemMetadata {
                name: format!("prompt-{id}"),
                source: source(id as u128, 1, ContextScope::Global, 0),
                kind: ContextKind::Prompt,
                required: false,
                content_bytes: 1,
                payload_bytes: 1,
            })
            .collect();
        let briefing = RunBriefing::render(
            briefing::CURRENT_REVISION,
            "default",
            "Starter",
            "Implement",
        )
        .unwrap();

        let ContextPlanOutcome::Planned(plan) =
            plan_context_resolution("default", state_id, 7, &metadata, Some(briefing), &bounds)
                .unwrap()
        else {
            panic!("the briefing must not count against the stored candidate limit");
        };
        assert_eq!(plan.included_prompts.len(), bounds.max_prompts - 1);
        assert_eq!(
            plan.omitted_prompts.len(),
            metadata.len() - plan.included_prompts.len()
        );
    }

    #[test]
    fn builtin_briefing_orders_at_global_position_zero_after_negative_and_before_tied_zero() {
        let state_id = Uuid::from_u128(1);
        let items = [
            (source(1, 1, ContextScope::Global, -1), "before briefing"),
            (source(2, 1, ContextScope::Global, 0), "tied at zero"),
            (
                source(
                    3,
                    1,
                    ContextScope::Project {
                        project_id: "default".into(),
                    },
                    -10,
                ),
                "project negative",
            ),
        ];
        let metadata: Vec<_> = items
            .iter()
            .map(|(src, body)| ContextItemMetadata {
                name: (*body).into(),
                source: src.clone(),
                kind: ContextKind::Prompt,
                required: true,
                content_bytes: body.len(),
                payload_bytes: body.len(),
            })
            .collect();
        let payloads: BTreeMap<_, _> = items
            .iter()
            .map(|(src, body)| {
                (
                    (src.item_id, src.revision),
                    ContextPayload::Prompt(PromptSpec {
                        body: (*body).into(),
                        required: true,
                    }),
                )
            })
            .collect();
        let briefing = RunBriefing::render(
            briefing::CURRENT_REVISION,
            "default",
            "Starter",
            "Implement",
        )
        .unwrap();
        let expected_body = briefing.body().to_string();
        let bounds = LaunchBounds::default();
        let ContextPlanOutcome::Planned(plan) =
            plan_context_resolution("default", state_id, 7, &metadata, Some(briefing), &bounds)
                .unwrap()
        else {
            panic!("expected planned context");
        };
        let LaunchContextOutcome::Resolved(resolved) =
            assemble_resolved_context("default", state_id, 7, plan, &payloads, &bounds).unwrap()
        else {
            panic!("expected resolved context");
        };
        assert_eq!(
            resolved.instructions,
            format!("before briefing\n\n{expected_body}\n\ntied at zero\n\nproject negative")
        );
        assert_eq!(resolved.prompts.len(), 4);
        assert!(matches!(
            &resolved.prompts[0].source,
            PromptSource::Item(src) if src.item_id == Uuid::from_u128(1)
        ));
        assert_eq!(
            resolved.prompts[1].source,
            PromptSource::Builtin {
                builtin: briefing::BuiltinPrompt::RunBriefing,
                revision: briefing::CURRENT_REVISION,
                scope: ContextScope::Global,
                position: 0,
            }
        );
        assert!(matches!(
            &resolved.prompts[2].source,
            PromptSource::Item(src) if src.item_id == Uuid::from_u128(2)
        ));
        assert!(matches!(
            &resolved.prompts[3].source,
            PromptSource::Item(src) if src.item_id == Uuid::from_u128(3)
        ));
    }
}
