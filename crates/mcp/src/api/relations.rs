//! Direct, grant-scoped issue relation edits in the configured instance.
use super::*;
use shunt_api::issues::ChangeDuplicate;

const BLOCKER: &str = "change_issue_blocker";
const PARENT: &str = "change_issue_parent";
const DUPLICATE: &str = "change_issue_duplicate";
const UNKNOWN: &str = "Issue relation edit outcome unknown. Inspect the current relation before deciding whether to make another edit.";

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, BLOCKER | DUPLICATE | PARENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EdgeOperation {
    Add,
    Remove,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Blocker {
    dependent_project: String,
    dependent: String,
    prerequisite_project: String,
    prerequisite: String,
    operation: EdgeOperation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Duplicate {
    project: String,
    alias: String,
    edit: ChangeDuplicate<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Parent {
    project: String,
    child: String,
    edit: ChangeDuplicate<String>,
}

impl Api {
    pub(super) async fn relation_call(&self, name: &str, args: Value) -> Result<Value> {
        let request = match name {
            BLOCKER => {
                let b: Blocker = parse(args)?;
                ensure!(
                    valid_project(&b.dependent_project) && valid_project(&b.prerequisite_project),
                    "expected project IDs within the configured instance"
                );
                ensure!(
                    valid_issue(&b.dependent) && valid_issue(&b.prerequisite),
                    "expected bare issue numbers or UUIDs"
                );
                let base = self
                    .root
                    .strip_suffix("/projects")
                    .expect("API projects root");
                let method = match b.operation {
                    EdgeOperation::Add => Method::PUT,
                    EdgeOperation::Remove => Method::DELETE,
                };
                self.request(
                    method,
                    format!("{base}/issues/{}/blockers/{}", b.dependent, b.prerequisite),
                )
                .query(&[
                    ("dependent_project", b.dependent_project),
                    ("prerequisite_project", b.prerequisite_project),
                ])
            }
            DUPLICATE | PARENT => {
                let (project, source, edit, path) = if name == PARENT {
                    let Parent {
                        project,
                        child,
                        edit,
                    } = parse(args)?;
                    (project, child, edit, "parent")
                } else {
                    let Duplicate {
                        project,
                        alias,
                        edit,
                    } = parse(args)?;
                    (project, alias, edit, "duplicate")
                };
                let url = format!("{}/{path}", self.issue(&project, &source)?);
                let edit = edit.try_map(|issue| {
                    ensure!(valid_issue(&issue), "expected a bare issue number or UUID");
                    Ok::<_, anyhow::Error>(issue)
                })?;
                self.request(Method::POST, url).json(&edit)
            }
            _ => unreachable!("only recognized relation tools reach this dispatcher"),
        };
        // A 204 confirms the desired conditional operation was handled, not
        // that storage changed. Ignore all other upstream response bodies.
        let response = request.send().await.map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let code = response.status();
        if code == reqwest::StatusCode::CONFLICT {
            bail!(
                "Shunt rejected the relation edit (HTTP 409). Inspect the current relation before deciding whether to make another edit."
            );
        }
        if code == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({"acknowledged":true}));
        }
        if code.is_server_error() || code.is_success() {
            bail!("{UNKNOWN} (HTTP {})", code.as_u16());
        }
        bail!("Shunt rejected the request (HTTP {})", code.as_u16());
    }
}

pub(super) fn tools() -> [Value; 3] {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let issue =
        json!({"type":"string","description":"Bare issue number as a string, or issue UUID."});
    let add_remove = |action| {
        schema(
            json!({"action":{"const":action},"target":issue}),
            &["action", "target"],
        )
    };
    let blocker = tool(
        BLOCKER,
        "Add or remove a specific blocker edge between two issues. One endpoint must be routed to you in the same project, or you need edit-issue or edit-issue-relations in both projects. The prerequisite blocks the dependent. Inspect the relation after a conflict or uncertain outcome.",
        schema(
            json!({"dependent_project":project,"dependent":issue,"prerequisite_project":project,"prerequisite":issue,"operation":{"type":"string","enum":["add","remove"]}}),
            &[
                "dependent_project",
                "dependent",
                "prerequisite_project",
                "prerequisite",
                "operation",
            ],
        ),
        false,
    );
    let duplicate = tool(
        DUPLICATE,
        "Set a duplicate target on an alias with add, conditionally change it from one target to another with move, or remove only the specified target. Without edit-issue or edit-issue-relations, each changed edge needs a routed endpoint. A move requires the alias or both targets routed to you. All operands must be in the same project. Inspect the relation after a conflict or uncertain outcome.",
        schema(
            json!({"project":project,"alias":issue,"edit":{"type":"object","oneOf":[
                add_remove("add"),
                schema(json!({"action":{"const":"move"},"from":issue,"to":issue}), &["action","from","to"]),
                add_remove("remove")
            ]}}),
            &["project", "alias", "edit"],
        ),
        false,
    );
    let parent = tool(
        PARENT,
        "Set a parent on a child with add, conditionally change it from one target to another with move, or remove only the specified target. Without edit-issue or edit-issue-relations, each changed edge needs a routed endpoint. A move requires the child or both targets routed to you. All operands must be in the same project. Inspect the relation after a conflict or uncertain outcome.",
        schema(
            json!({"project":project,"child":issue,"edit":{"type":"object","oneOf":[
                add_remove("add"),
                schema(json!({"action":{"const":"move"},"from":issue,"to":issue}), &["action","from","to"]),
                add_remove("remove")
            ]}}),
            &["project", "child", "edit"],
        ),
        false,
    );
    [blocker, duplicate, parent]
}
