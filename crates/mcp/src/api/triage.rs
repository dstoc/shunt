//! Grant-scoped issue writes. No routed preflight or ambient issue selector.
use super::*;
use shunt_api::issues::{
    CreateIssue, Created, EditIssue, ISSUE_DESCRIPTION_LIMIT, ISSUE_TITLE_LIMIT, LabelChange,
    LabelChangeReceipt, LabelOperation, valid_label, valid_title,
};

const CREATE: &str = "create_issue";
const EDIT: &str = "edit_issue";
const TITLE: &str = "edit_issue_title";
const LABEL: &str = "change_issue_label";

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, CREATE | EDIT | TITLE | LABEL)
}

// Account for worst-case JSON escapes in each bounded field.
pub(crate) fn large_frame_limit(name: &str) -> Option<usize> {
    match name {
        CREATE | EDIT => Some(6 * (ISSUE_TITLE_LIMIT + ISSUE_DESCRIPTION_LIMIT) + 1024),
        TITLE => Some(6 * ISSUE_TITLE_LIMIT + 1024),
        _ => None,
    }
}
const _: () =
    assert!(6 * (ISSUE_TITLE_LIMIT + ISSUE_DESCRIPTION_LIMIT) + 1024 <= config::MAX_FRAME);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    project: String,
    request_id: Uuid,
    workflow_id: Option<Uuid>,
    parent: Option<String>,
    title: String,
    description: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Title {
    project: String,
    issue: String,
    base_version: Option<i64>,
    title: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    project: String,
    issue: String,
    base_version: Option<i64>,
    title: Option<String>,
    description: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Label {
    project: String,
    issue: String,
    base_version: Option<i64>,
    label: String,
    operation: LabelOperation,
}
const CREATE_RECOVERY: &str = "Issue creation outcome unknown. Resend only the original project, request ID, workflow selector, title and description.";
const EDIT_RECOVERY: &str = "Issue edit outcome unknown. Inspect the current issue before deciding whether to make another edit.";

async fn write(request: reqwest::RequestBuilder, create: bool) -> Result<Response> {
    let unknown = if create {
        CREATE_RECOVERY
    } else {
        EDIT_RECOVERY
    };
    let response = request.send().await.map_err(|_| anyhow::anyhow!(unknown))?;
    let code = response.status();
    if code == reqwest::StatusCode::CONFLICT {
        if create {
            bail!(
                "Shunt rejected issue creation (HTTP 409). Check the original project, request ID and intent; do not substitute a new ID to retry an uncertain creation."
            );
        }
        bail!(
            "Shunt rejected the edit (HTTP 409). Inspect the current issue before deciding whether to make a new edit."
        );
    }
    ensure!(
        !code.is_server_error(),
        "{unknown} (HTTP {})",
        code.as_u16()
    );
    ensure!(
        code.is_success(),
        "Shunt rejected the request (HTTP {})",
        code.as_u16()
    );
    Ok(response)
}

async fn receipt<T: DeserializeOwned + serde::Serialize>(
    response: Response,
    unknown: &'static str,
) -> Result<Value> {
    let value = read_json(response)
        .await
        .map_err(|_| anyhow::anyhow!(unknown))?;
    let projection = T::deserialize(value).map_err(|_| anyhow::anyhow!(unknown))?;
    Ok(serde_json::to_value(projection)?)
}

impl Api {
    pub(super) async fn triage_call(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            CREATE => {
                let Create {
                    project,
                    request_id,
                    workflow_id,
                    parent,
                    title,
                    description,
                } = parse(args)?;
                ensure!(
                    valid_title(&title),
                    "expected a nonblank title of at most 8192 UTF-8 bytes"
                );
                ensure!(
                    description
                        .as_ref()
                        .is_none_or(|d| d.len() <= ISSUE_DESCRIPTION_LIMIT),
                    "description exceeds 8192 UTF-8 bytes"
                );
                ensure!(
                    parent.as_deref().is_none_or(valid_issue),
                    "expected parent issue number or UUID"
                );
                let request = self.request(Method::POST, self.issues(&project)?).json(
                    &CreateIssue::<String> {
                        request_id,
                        title,
                        description,
                        workflow_id,
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        parent,
                        duplicate_of: None,
                    },
                );
                receipt::<Created>(write(request, true).await?, CREATE_RECOVERY).await
            }
            EDIT | TITLE => {
                let Edit {
                    project,
                    issue,
                    base_version,
                    title,
                    description,
                } = if name == TITLE {
                    let Title {
                        project,
                        issue,
                        base_version,
                        title,
                    } = parse(args)?;
                    Edit {
                        project,
                        issue,
                        base_version,
                        title: Some(title),
                        description: None,
                    }
                } else {
                    parse(args)?
                };
                ensure!(
                    title.is_some() || description.is_some(),
                    "provide a title or description"
                );
                ensure!(
                    base_version.is_none_or(|version| version > 0),
                    "expected a positive issue version"
                );
                ensure!(
                    title.as_deref().is_none_or(valid_title),
                    "expected a nonblank title of at most 8192 UTF-8 bytes"
                );
                ensure!(
                    description
                        .as_ref()
                        .is_none_or(|d| d.len() <= ISSUE_DESCRIPTION_LIMIT),
                    "description exceeds 8192 UTF-8 bytes"
                );
                let request = self
                    .request(Method::PATCH, self.issue(&project, &issue)?)
                    .json(&EditIssue {
                        task: title,
                        description,
                        base_version,
                    });
                let response = write(request, false).await?;
                ensure!(
                    response.status() == reqwest::StatusCode::NO_CONTENT,
                    "{EDIT_RECOVERY}"
                );
                Ok(json!({"updated":true}))
            }
            LABEL => {
                let Label {
                    project,
                    issue,
                    base_version,
                    label,
                    operation,
                } = parse(args)?;
                ensure!(
                    base_version.is_none_or(|version| version > 0),
                    "expected a positive issue version"
                );
                ensure!(
                    valid_label(&label),
                    "expected a label of 1 to 64 UTF-8 bytes without control characters or surrounding whitespace"
                );
                let url = format!("{}/labels", self.issue(&project, &issue)?);
                let request = self.request(Method::PATCH, url).json(&LabelChange {
                    base_version,
                    label,
                    operation,
                });
                receipt::<LabelChangeReceipt>(write(request, false).await?, EDIT_RECOVERY).await
            }
            _ => unreachable!("only recognized triage tools reach this dispatcher"),
        }
    }
}

pub(super) fn tools() -> [Value; 4] {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let issue =
        json!({"type":"string","description":"Bare issue number as a string or issue UUID."});
    let title = json!({"type":"string","minLength":1,"maxLength":ISSUE_TITLE_LIMIT,"description":"Nonblank issue title, at most 8192 UTF-8 bytes."});
    let base = json!({"type":"integer","minimum":1,"description":"Observed issue version."});
    let mut create = tool(
        CREATE,
        "Create an issue in the selected workflow's initial state. If omitted, use the project's default workflow. Requires create-issue. To retry an uncertain result, use the same request UUID, project, workflow selector and content.",
        schema(
            json!({"project":project,"request_id":request_id_schema(),"parent":{"type":"string","description":"Optional parent issue number or UUID in the same project."},"workflow_id":{"type":"string","format":"uuid","description":"Optional active workflow UUID within this instance. Defaults to the project's workflow."},"title":title,"description":{"type":"string","maxLength":ISSUE_DESCRIPTION_LIMIT,"description":"Optional description up to 8192 UTF-8 bytes."}}),
            &["project", "title"],
        ),
        false,
    );
    create["annotations"]["destructiveHint"] = json!(false);
    let mut edit_schema = schema(
        json!({"project":project,"issue":issue,"base_version":base,"title":title,
               "description":{"type":"string","maxLength":ISSUE_DESCRIPTION_LIMIT,
                              "description":"Replacement description, up to 8192 UTF-8 bytes. An empty string clears it."}}),
        &["project", "issue"],
    );
    edit_schema["anyOf"] = json!([{"required":["title"]},{"required":["description"]}]);
    let mut edit = tool(
        EDIT,
        "Replace the title, description, or both in one edit. Omit the version to edit the current issue. Requires edit-issue. Even an unchanged edit advances the version. Inspect before another edit after conflict or uncertain outcome.",
        edit_schema,
        false,
    );
    let mut title = tool(
        TITLE,
        "Replace the title of an issue. Omit the version to edit the current issue. Requires edit-issue. Even an unchanged title advances the version. Inspect before another edit after conflict or uncertain outcome.",
        schema(
            json!({"project":project,"issue":issue,"base_version":base,"title":title}),
            &["project", "issue", "title"],
        ),
        false,
    );
    let mut label = tool(
        LABEL,
        "Add or remove one exact case-sensitive label. Omit the version to update the current label set. Requires edit-issue or the legacy edit-labels grant. Inspect before another edit after conflict or uncertain outcome.",
        schema(
            json!({"project":project,"issue":issue,"base_version":base,"operation":{"type":"string","enum":["add","remove"]},"label":{"type":"string","minLength":1,"maxLength":64,"description":"Exact label, at most 64 UTF-8 bytes. No surrounding whitespace or controls."}}),
            &["project", "issue", "operation", "label"],
        ),
        false,
    );
    for t in [&mut edit, &mut title, &mut label] {
        t["annotations"]["idempotentHint"] = json!(false);
    }
    [create, edit, title, label]
}
