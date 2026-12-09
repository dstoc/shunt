use super::{
    Api, ContextSummary, Kind, Method, Result, Scope, Value, ensure, json, parse, schema, tool,
    uuid,
};
use serde::{Deserialize, Serialize};
use shunt_api::context::{
    ENV_VALUE_LIMIT, Item, MAX_PATH_BYTES, NAME_LIMIT, PROMPT_BODY_LIMIT, PUT_LIMIT, Put,
    REPO_REF_LIMIT, REPO_SOURCE_LIMIT, SKILL_MAX_FILE_BYTES, SKILL_MAX_FILES,
    SKILL_MAX_TOTAL_BYTES,
};

const CREATE: &str = "create_project_context";
const REPLACE: &str = "replace_project_context";
const DELETE: &str = "delete_project_context";

pub(crate) const MAX_CONTEXT_FRAME: usize = PUT_LIMIT + 1024;

pub(super) fn recognized(name: &str) -> bool {
    matches!(name, CREATE | REPLACE | DELETE)
}

pub(super) fn large_frame_limit(name: &str) -> Option<usize> {
    matches!(name, CREATE | REPLACE).then_some(MAX_CONTEXT_FRAME)
}

// Keep writes strict without changing the forward-compatible read projection.
// The server remains authoritative for name/path/ref semantics and permissions.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Payload {
    Prompt {
        body: String,
        required: bool,
    },
    Skill {
        files: Vec<File>,
    },
    Repository {
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
        checkout_dir: String,
    },
    Env {
        value: String,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: String,
    content: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    project: String,
    item: String,
    state: Option<String>,
    base_revision: Option<i64>,
    position: i64,
    name: String,
    payload: Payload,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    project: String,
    item: String,
    base_revision: i64,
}

impl Payload {
    fn validate_bounds(&self) -> Result<()> {
        let text = |s: &str, max: usize| s.len() <= max && !s.contains('\0');
        let valid = match self {
            Self::Prompt { body, .. } => text(body, PROMPT_BODY_LIMIT) && !body.trim().is_empty(),
            Self::Skill { files } => {
                (1..=SKILL_MAX_FILES).contains(&files.len())
                    && files.iter().all(|f| {
                        !f.path.is_empty()
                            && text(&f.path, MAX_PATH_BYTES)
                            && text(&f.content, SKILL_MAX_FILE_BYTES)
                    })
                    && files
                        .iter()
                        .map(|f| f.path.len() + f.content.len())
                        .sum::<usize>()
                        <= SKILL_MAX_TOTAL_BYTES
            }
            Self::Repository {
                source,
                reference,
                checkout_dir,
            } => {
                !source.is_empty()
                    && text(source, REPO_SOURCE_LIMIT)
                    && reference
                        .as_ref()
                        .is_none_or(|r| !r.is_empty() && text(r, REPO_REF_LIMIT))
                    && !checkout_dir.is_empty()
                    && text(checkout_dir, MAX_PATH_BYTES)
            }
            Self::Env { value } => text(value, ENV_VALUE_LIMIT),
        };
        ensure!(valid, "invalid context payload size or text");
        Ok(())
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Prompt { .. } => Kind::Prompt,
            Self::Skill { .. } => Kind::Skill,
            Self::Repository { .. } => Kind::Repository,
            Self::Env { .. } => Kind::Env,
        }
    }
}

impl Api {
    pub(super) async fn context_write(&self, op: &str, args: Value) -> Result<Value> {
        let url = |project: &str, item| -> Result<String> {
            Ok(format!("{}/context/items/{item}", self.project(project)?))
        };
        let (project, item, base, expected, request) = if op == DELETE {
            let Delete {
                project,
                item,
                base_revision,
            } = parse(args)?;
            let item = uuid(&item, "expected a context item UUID")?;
            ensure!(
                base_revision > 0,
                "expected a positive context base revision"
            );
            let request = self
                .request(Method::DELETE, url(&project, item)?)
                .query(&[("base_revision", base_revision)]);
            (project, item, base_revision, None, request)
        } else {
            // A create always uses revision zero. Reject a supplied field (even null).
            ensure!(
                op != CREATE || args.get("base_revision").is_none(),
                "create does not accept a base revision"
            );
            let Save {
                project,
                item,
                state,
                base_revision,
                position,
                name,
                payload,
            } = parse(args)?;
            let item = uuid(&item, "expected a context item UUID")?;
            let base_revision = if op == CREATE {
                0
            } else {
                base_revision
                    .filter(|v| *v > 0)
                    .ok_or_else(|| anyhow::anyhow!("expected a positive context base revision"))?
            };
            let state_id = state
                .map(|s| uuid(&s, "expected a workflow state UUID"))
                .transpose()?;
            let scope = match state_id {
                Some(state_id) => Scope::ProjectState {
                    project_id: project.clone(),
                    state_id,
                },
                None => Scope::Project {
                    project_id: project.clone(),
                },
            };
            ensure!(
                !name.trim().is_empty()
                    && name.len() <= NAME_LIMIT
                    && !name.chars().any(char::is_control),
                "invalid context name"
            );
            payload.validate_bounds()?;
            let kind = payload.kind();
            let request = self.request(Method::PUT, url(&project, item)?).json(&Put {
                base_revision,
                item: Item {
                    scope,
                    position,
                    name: name.clone(),
                    payload,
                },
            });
            (
                project,
                item,
                base_revision,
                Some((state_id, position, name, kind)),
                request,
            )
        };
        const UNKNOWN: &str = "Context write outcome unknown. Read the current project context before deciding what to do. No retry was made.";
        let response = request.send().await.map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let status = response.status();
        ensure!(
            status != reqwest::StatusCode::CONFLICT,
            "Shunt rejected the context write (HTTP 409). Read the current project context before deciding what to do. No retry was made."
        );
        ensure!(!status.is_server_error(), "{UNKNOWN}");
        ensure!(
            status.is_success(),
            "Shunt rejected the context write (HTTP {})",
            status.as_u16()
        );
        let value = super::super::read_json(response)
            .await
            .map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let receipt = ContextSummary::deserialize(value).map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let m = &receipt.metadata;
        let state = match &m.scope {
            Scope::Project { project_id } if project_id == &project => None,
            Scope::ProjectState {
                project_id,
                state_id,
            } if project_id == &project && !state_id.is_nil() => Some(*state_id),
            _ => anyhow::bail!("{UNKNOWN}"),
        };
        ensure!(
            receipt.deleted == (op == DELETE)
                && m.item_id == item
                && base.checked_add(1) == Some(m.revision)
                && m.activity_sequence > 0
                && expected.is_none_or(|(id, pos, name, kind)| id == state
                    && pos == m.position
                    && name == m.name
                    && kind == m.kind),
            "{UNKNOWN}"
        );
        Ok(serde_json::to_value(receipt)?)
    }
}

pub(super) fn tools() -> [Value; 3] {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let item = json!({"type":"string","format":"uuid","description":"Context item UUID. For create, choose a fresh UUID."});
    let base = json!({"type":"integer","minimum":1,"description":"Current observed revision."});
    let tag = |kind: &str| json!({"type":"string","const":kind});
    let text = |max| json!({"type":"string","maxLength":max});
    let payload = json!({"oneOf":[
        schema(json!({"kind":tag("prompt"),"body":text(PROMPT_BODY_LIMIT),"required":{"type":"boolean"}}),&["kind","body","required"]),
        schema(json!({"kind":tag("skill"),"files":{"type":"array","minItems":1,"maxItems":SKILL_MAX_FILES,"items":schema(json!({"path":text(MAX_PATH_BYTES),"content":text(SKILL_MAX_FILE_BYTES)}),&["path","content"])}}),&["kind","files"]),
        schema(json!({"kind":tag("repository"),"source":text(REPO_SOURCE_LIMIT),"reference":text(REPO_REF_LIMIT),"checkout_dir":text(MAX_PATH_BYTES)}),&["kind","source","checkout_dir"]),
        schema(json!({"kind":tag("env"),"value":text(ENV_VALUE_LIMIT)}),&["kind","value"])
    ]});
    let create = json!({"project":project,"item":item,"state":{"type":"string","format":"uuid","description":"Workflow state UUID. Omit for project-wide context."},
        "position":{"type":"integer"},"name":{"type":"string","maxLength":NAME_LIMIT},"payload":payload});
    let mut replace = create.clone();
    replace["base_revision"] = base.clone();
    let mut tools = [
        tool(
            CREATE,
            "Create project or project-state context for future launches (manage-context). Supply complete intended launch configuration. Never include credentials or secrets.",
            schema(create, &["project", "item", "position", "name", "payload"]),
            false,
        ),
        tool(
            REPLACE,
            "Replace the complete project context item at the observed revision (manage-context). Changes affect future launches. Omit state for project-wide scope. Do not change kind or include credentials or secrets.",
            schema(
                replace,
                &[
                    "project",
                    "item",
                    "position",
                    "name",
                    "payload",
                    "base_revision",
                ],
            ),
            false,
        ),
        tool(
            DELETE,
            "Tombstone project context at the observed revision (manage-context). Removes it from future launches without purging earlier revisions. The item cannot be restored.",
            schema(
                json!({"project":project,"item":item,"base_revision":base}),
                &["project", "item", "base_revision"],
            ),
            false,
        ),
    ];
    for t in &mut tools {
        t["annotations"]["idempotentHint"] = json!(false);
    }
    tools[0]["annotations"]["destructiveHint"] = json!(false);
    tools
}
