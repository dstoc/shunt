//! Tools for the fixed instance configuration routes, never project-scoped routes.
use super::*;
use reqwest::StatusCode;
use shunt_api::config::{
    MAX_WORKFLOW_EDIT_BYTES, Policy, ReplacePolicy, WorkflowDefinition, WorkflowPage,
};

const MAX_POLICY_SOURCE: usize = 16 * 1024;
// A JSON string can encode each source byte as a six-byte escape. Allow the
// operation's actual bound plus a small outer JSON-RPC envelope, not arbitrary uploads.
pub(crate) fn large_frame_limit(name: &str) -> Option<usize> {
    match name {
        "create_workflow" | "replace_workflow" => Some(MAX_WORKFLOW_EDIT_BYTES + 1024),
        "replace_routing_policy" => Some(MAX_POLICY_SOURCE * 6 + 1024),
        _ => None,
    }
}
pub(crate) const MAX_FRAME: usize = MAX_POLICY_SOURCE * 6 + 1024;
const _: () = assert!(MAX_WORKFLOW_EDIT_BYTES + 1024 <= MAX_FRAME);

pub(crate) fn recognized(name: &str) -> bool {
    matches!(
        name,
        "list_workflows"
            | "show_workflow"
            | "create_workflow"
            | "replace_workflow"
            | "retire_workflow"
            | "show_routing_policy"
            | "replace_routing_policy"
    )
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    after: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    workflow_id: Uuid,
    revision: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    definition: WorkflowDefinition,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retire {
    workflow_id: Uuid,
    base_revision: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn response(request: reqwest::RequestBuilder, write: bool) -> Result<Response> {
    let on_failure = if write {
        "Configuration write outcome unknown. Read the current configuration before deciding what to do."
    } else {
        "Shunt is unavailable"
    };
    let response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!(on_failure))?;
    if write && response.status() == StatusCode::CONFLICT {
        bail!(
            "Shunt rejected the configuration change (HTTP 409). Read the current configuration and reconsider the change; no retry was made."
        );
    }
    ensure!(
        response.status().is_success(),
        "Shunt rejected the request (HTTP {})",
        response.status().as_u16()
    );
    Ok(response)
}
impl Api {
    pub(super) async fn config_call(&self, name: &str, args: Value) -> Result<Value> {
        let base = self
            .root
            .strip_suffix("/projects")
            .expect("API projects root");
        let workflows = format!("{base}/workflows");
        let policy = format!("{base}/policy");
        match name {
            "list_workflows" => {
                let List { after } = parse(args)?;
                ensure!(
                    after.is_none_or(|id| !id.is_nil()),
                    "invalid workflow cursor"
                );
                let mut r = self.request(Method::GET, workflows);
                if let Some(id) = after {
                    r = r.query(&[("after", id)]);
                }
                bounded_json::<WorkflowPage>(response(r, false).await?).await
            }
            "show_workflow" => {
                let Show {
                    workflow_id,
                    revision,
                } = parse(args)?;
                ensure!(
                    !workflow_id.is_nil() && revision != Some(0),
                    "expected workflow UUID and positive revision"
                );
                let mut r = self.request(Method::GET, format!("{workflows}/{workflow_id}"));
                if let Some(v) = revision {
                    r = r.query(&[("revision", v)]);
                }
                bounded_json::<WorkflowDefinition>(response(r, false).await?).await
            }
            "create_workflow" | "replace_workflow" => {
                if name == "create_workflow" {
                    ensure!(
                        args["definition"].get("revision").is_none(),
                        "omit the revision for a new workflow"
                    );
                }
                let Save { definition } = parse(args)?;
                ensure!(
                    !definition.id.is_nil() && !definition.initial_state_id.is_nil(),
                    "expected workflow and initial state UUIDs"
                );
                let (method, url) = if name == "create_workflow" {
                    (Method::POST, workflows)
                } else {
                    ensure!(
                        definition.revision > 0,
                        "expected the revision observed in show_workflow"
                    );
                    (Method::PUT, format!("{workflows}/{}", definition.id))
                };
                let bytes = serde_json::to_vec(&definition)?;
                ensure!(
                    bytes.len() <= MAX_WORKFLOW_EDIT_BYTES,
                    "workflow definition exceeds size limit"
                );
                let r = self
                    .request(method, url)
                    .header("content-type", "application/json")
                    .body(bytes);
                bounded_json::<WorkflowDefinition>(response(r, true).await?).await
            }
            "retire_workflow" => {
                let Retire {
                    workflow_id,
                    base_revision,
                } = parse(args)?;
                ensure!(
                    !workflow_id.is_nil() && base_revision > 0,
                    "expected workflow UUID and positive observed revision"
                );
                let r = self
                    .request(Method::DELETE, format!("{workflows}/{workflow_id}"))
                    .query(&[("base_revision", base_revision)]);
                ensure!(
                    response(r, true).await?.status() == StatusCode::NO_CONTENT,
                    "invalid Shunt retirement response"
                );
                Ok(json!({"workflow_id":workflow_id,"retired":true}))
            }
            "show_routing_policy" => {
                let Empty {} = parse(args)?;
                bounded_json::<Policy>(response(self.request(Method::GET, policy), false).await?)
                    .await
            }
            "replace_routing_policy" => {
                let req: ReplacePolicy = parse(args)?;
                ensure!(
                    req.base_revision > 0 && req.source.len() <= MAX_POLICY_SOURCE,
                    "expected a positive observed revision and at most 16 KiB of routing source"
                );
                bounded_json::<Policy>(
                    response(self.request(Method::PUT, policy).json(&req), true).await?,
                )
                .await
            }
            _ => bail!("unknown tool"),
        }
    }
}
fn definition_schema(edit: bool) -> Value {
    let id = json!({"type":"string","format":"uuid"});
    let string = json!({"type":"string"});
    let pos = json!({"type":"integer","minimum":0});
    let state = schema(
        json!({"id":id,"name":string,"position":pos,"category":{"enum":["backlog","active","terminal"]}}),
        &["id", "name", "position", "category"],
    );
    let actor = json!({"oneOf":[schema(json!({"kind":{"enum":["user","agent"]}}),&["kind"]),schema(json!({"kind":{"const":"external"},"name":string}),&["kind","name"])]});
    let requirement = schema(
        json!({"name":string,"kind":{"enum":["text","link","pull_request","file","folder"]},"content_type_prefix":string}),
        &["name"],
    );
    let transition = schema(
        json!({"id":id,"source_state_id":id,"destination_state_id":id,"action":string,"actors":{"type":"array","items":actor},"requirements":{"type":"array","items":requirement}}),
        &["id", "source_state_id", "destination_state_id", "action"],
    );
    let mut props = json!({"id":id,"name":string,"description":string,"initial_state_id":id,"states":{"type":"array","items":state},"transitions":{"type":"array","items":transition}});
    let mut required = vec!["id", "name", "initial_state_id", "states", "transitions"];
    if edit {
        props["revision"] = json!({"type":"integer","minimum":1,"description":"Current revision from show_workflow."});
        required.push("revision");
    }
    schema(props, &required)
}
pub(super) fn tools() -> Vec<Value> {
    let id = json!({"type":"string","format":"uuid"});
    let revision = json!({"type":"integer","minimum":1});
    let write = |name, description, input| {
        let mut t = tool(name, description, input, false);
        t["annotations"]["idempotentHint"] = json!(false);
        t
    };
    vec![
        tool(
            "list_workflows",
            "List shared workflows in the configured instance. Continue with next_after. Requires read-workflows or manage-workflows.",
            schema(json!({"after":id}), &[]),
            true,
        ),
        tool(
            "show_workflow",
            "Read a complete workflow definition. Omit revision for its current definition.",
            schema(
                json!({"workflow_id":id,"revision":revision}),
                &["workflow_id"],
            ),
            true,
        ),
        write(
            "create_workflow",
            "Create a shared workflow from a complete definition with new UUIDs. Requires manage-workflows.",
            schema(
                json!({"definition":definition_schema(false)}),
                &["definition"],
            ),
        ),
        write(
            "replace_workflow",
            "Publish a complete workflow definition using its observed revision. On conflict read the current workflow and reconsider; do not retry automatically.",
            schema(
                json!({"definition":definition_schema(true)}),
                &["definition"],
            ),
        ),
        write(
            "retire_workflow",
            "Retire an unused workflow at its observed revision. Requires manage-workflows.",
            schema(
                json!({"workflow_id":id,"base_revision":revision}),
                &["workflow_id", "base_revision"],
            ),
        ),
        tool(
            "show_routing_policy",
            "Read the complete instance routing policy and current revision. Requires manage-routing-policy.",
            schema(json!({}), &[]),
            true,
        ),
        write(
            "replace_routing_policy",
            "Replace the complete instance routing policy using the revision from show_routing_policy. An empty source clears the policy. Requires manage-routing-policy.",
            schema(
                json!({"base_revision":revision,"source":{"type":"string","description":"Complete Rego source, at most 16 KiB UTF-8."}}),
                &["base_revision", "source"],
            ),
        ),
    ]
}
