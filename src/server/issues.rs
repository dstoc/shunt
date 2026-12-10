use super::*;
use crate::issue_edit::EditIssue;
use crate::issue_list::{IssueList, IssuePage};
use axum::extract::rejection::{JsonRejection, QueryRejection};

pub(super) async fn edit(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    edit_with_scope(app, key, id.to_string(), None, body).await
}

pub(super) async fn edit_with_scope(
    app: App,
    key: String,
    id: String,
    scope: Option<String>,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let edit = body
        .map(|Json(edit)| edit)
        .map_err(|_| Error::Invalid("invalid issue edit"));
    let path = scope.as_ref().map_or_else(
        || format!("/v1/issues/{id}"),
        |project| format!("/v1/projects/{project}/issues/{id}"),
    );
    match app
        .change(move |db| match scope {
            Some(project) => db.edit_issue_as(&key, Some(&project), id.as_str(), edit),
            None => {
                let id =
                    Uuid::parse_str(&id).map_err(|_| Error::Invalid("expected an issue UUID"))?;
                db.edit_issue(&key, id, edit)
            }
        })
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(ApiError::Domain(Error::Conflict(reason))) => Ok((
            StatusCode::CONFLICT,
            format!("{reason}. Fetch the current issue with GET {path}"),
        )
            .into_response()),
        Err(error) => Err(error),
    }
}

/// Validate syntax before dispatching to a transaction that can expire old work.
#[derive(serde::Deserialize)]
#[serde(try_from = "String")]
pub(super) struct BareIssuePath(pub(super) String);

impl TryFrom<String> for BareIssuePath {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        use crate::issue_reference::IssueReference;
        match value.parse() {
            Ok(IssueReference::Id(_) | IssueReference::Number { project: None, .. }) => {
                Ok(Self(value))
            }
            _ => Err("expected an issue UUID or positive number"),
        }
    }
}

pub(super) fn require_legacy_issue_uuid(
    project: Option<&str>,
    id: &str,
) -> Result<(), &'static str> {
    if project.is_none() && Uuid::parse_str(id).is_err() {
        return Err("expected an issue UUID for an unscoped path");
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(try_from = "OwnerIssuePathParams")]
pub(super) struct OwnerIssuePath {
    pub(super) project: Option<String>,
    pub(super) id: String,
}

#[derive(serde::Deserialize)]
struct OwnerIssuePathParams {
    project: Option<String>,
    id: String,
}

impl TryFrom<OwnerIssuePathParams> for OwnerIssuePath {
    type Error = &'static str;

    fn try_from(path: OwnerIssuePathParams) -> Result<Self, Self::Error> {
        require_legacy_issue_uuid(path.project.as_deref(), &path.id)?;
        Ok(Self {
            project: path.project,
            id: path.id,
        })
    }
}

pub(super) async fn consent(
    State(app): State<App>,
    Path(OwnerIssuePath { project, id }): Path<OwnerIssuePath>,
    headers: HeaderMap,
) -> Result<Json<crate::issue_consent::Consent>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.issue_consent(&key, project.as_deref(), id.as_str()))
            .await?,
    ))
}

pub(super) async fn set_consent(
    State(app): State<App>,
    Path(OwnerIssuePath { project, id }): Path<OwnerIssuePath>,
    headers: HeaderMap,
    Json(change): Json<crate::issue_consent::SetConsent>,
) -> Result<Json<crate::issue_consent::Consent>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.set_issue_consent(&key, project.as_deref(), id.as_str(), change))
            .await?,
    ))
}

pub(super) async fn move_issue(
    State(app): State<App>,
    Path(OwnerIssuePath { project, id }): Path<OwnerIssuePath>,
    headers: HeaderMap,
    body: Result<Json<DirectMove<String, String>>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let body = body
        .map(|Json(body)| body)
        .map_err(|_| Error::Invalid("invalid issue move"));
    app.change(move |db| db.move_issue_with_selectors(&key, project.as_deref(), id.as_str(), body?))
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response())
}

#[derive(serde::Deserialize)]
#[serde(try_from = "RevokeClaimPathParams")]
pub(super) struct RevokeClaimPath {
    project: Option<String>,
    id: String,
    claim: Uuid,
}

#[derive(serde::Deserialize)]
struct RevokeClaimPathParams {
    project: Option<String>,
    id: String,
    claim: Uuid,
}

impl TryFrom<RevokeClaimPathParams> for RevokeClaimPath {
    type Error = &'static str;

    fn try_from(path: RevokeClaimPathParams) -> Result<Self, Self::Error> {
        require_legacy_issue_uuid(path.project.as_deref(), &path.id)?;
        Ok(Self {
            project: path.project,
            id: path.id,
            claim: path.claim,
        })
    }
}

pub(super) async fn revoke_claim(
    State(app): State<App>,
    Path(path): Path<RevokeClaimPath>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    app.change(move |db| {
        db.revoke_claim(&key, path.project.as_deref(), path.id.as_str(), path.claim)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn park(
    State(app): State<App>,
    Path(OwnerIssuePath { project, id }): Path<OwnerIssuePath>,
    headers: HeaderMap,
    body: Result<Json<IssueVersion>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    app.change(move |db| {
        db.park_issue(
            &key,
            project.as_deref(),
            id.as_str(),
            body.map(|Json(body)| body.base_version)
                .map_err(|_| Error::Invalid("invalid issue park")),
        )
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

use shunt_api::issues::IssueVersion;

pub(super) async fn resume(
    State(app): State<App>,
    Path(OwnerIssuePath { project, id }): Path<OwnerIssuePath>,
    headers: HeaderMap,
    body: Result<Json<IssueVersion>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let body = body.map_err(|_| Error::Invalid("invalid issue resume"));
    let path = project
        .as_ref()
        .map(|project| format!("/v1/projects/{project}/issues/{id}"));
    let result = app
        .change(move |db| {
            db.resume_issue(&key, project.as_deref(), id.as_str(), body?.base_version)
        })
        .await;
    if let (Some(path), Err(ApiError::Domain(Error::Conflict("stale issue version")))) =
        (path, &result)
    {
        return Ok((
            StatusCode::CONFLICT,
            format!("stale issue version. Fetch the current issue with GET {path}"),
        )
            .into_response());
    }
    result.map(|()| StatusCode::NO_CONTENT.into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentListQuery {
    #[serde(rename = "run_id")]
    _run_id: Option<Uuid>,
    #[serde(rename = "execution_id")]
    _execution_id: Option<Uuid>,
    #[serde(default)]
    claimed: bool,
    number: Option<i64>,
    search: Option<String>,
    state: Option<String>,
    workflow: Option<String>,
    effective_status: Option<shunt_api::issues::IssueStatus>,
    #[serde(default)]
    include_duplicates: bool,
    #[serde(default)]
    include_terminal: bool,
    workflow_revision: Option<u32>,
    limit: Option<usize>,
    cursor: Option<String>,
}

impl From<AgentListQuery> for IssueList {
    fn from(query: AgentListQuery) -> Self {
        Self {
            claimed: query.claimed,
            workflow: query.workflow,
            effective_status: query.effective_status,
            include_duplicates: query.include_duplicates,
            include_terminal: query.include_terminal,
            pending_proposals: false,
            number: query.number,
            search: query.search,
            state: query.state,
            workflow_revision: query.workflow_revision,
            limit: query.limit,
            cursor: query.cursor,
        }
    }
}

/// A run's admitted execution selects its project. Direct callers must use
/// the project-qualified issue collection even with only one named instance.
pub(super) async fn list_for_run(
    State(app): State<App>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
    agent: Result<Query<AgentListQuery>, QueryRejection>,
) -> Result<Json<IssuePage>, ApiError> {
    let key = bearer(&headers)?;
    let Some(scope) = issue_actor(actor)? else {
        return Err(ApiError::Domain(match Kind::of(&key) {
            Some(Kind::Owner | Kind::Integration) => {
                Error::Invalid("an explicit project is required")
            }
            _ => Error::Unauthorized,
        }));
    };
    let query = agent
        .map(|Query(query)| query.into())
        .map_err(|_| Error::Invalid("invalid issue list query"));
    Ok(Json(
        app.db(move |db| db.list_issues_for_agent(&key, scope, query))
            .await?,
    ))
}

pub(super) async fn list(
    State(app): State<App>,
    Path(project): Path<String>,
    headers: HeaderMap,
    query: Result<Query<IssueList>, QueryRejection>,
) -> Result<Json<IssuePage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid issue list query"));
    Ok(Json(
        app.db(move |db| db.list_issues(&key, Some(&project), query))
            .await?,
    ))
}

pub(super) async fn labels(
    State(app): State<App>,
    Path((project, BareIssuePath(issue))): Path<(String, BareIssuePath)>,
    headers: HeaderMap,
) -> Result<Json<crate::issue_labels::Labels>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.issue_labels(&key, &project, &issue))
            .await?,
    ))
}

pub(super) async fn change_label(
    State(app): State<App>,
    Path((project, BareIssuePath(issue))): Path<(String, BareIssuePath)>,
    headers: HeaderMap,
    body: Result<Json<crate::issue_labels::Change>, JsonRejection>,
) -> Result<Response, ApiError> {
    use crate::api_key::Kind;
    use crate::issue_labels::LabelChangeReceipt;

    let key = bearer(&headers)?;
    let integration = Kind::of(&key) == Some(Kind::Integration);
    let change = body
        .map(|Json(change)| change)
        .map_err(|_| Error::Invalid("invalid issue label change"));
    let wake = app.wake.clone();
    let (labels, changed) = app
        .db(move |db| {
            let (labels, changed) = db.change_issue_label(&key, &project, &issue, change)?;
            if changed {
                wake.send_replace(());
            }
            Ok((labels, changed))
        })
        .await?;
    if integration {
        return Ok(Json(LabelChangeReceipt {
            version: labels.version,
            changed,
        })
        .into_response());
    }
    Ok(Json(labels).into_response())
}
