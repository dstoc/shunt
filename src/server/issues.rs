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
    edit_with_scope(app, key, id, None, body).await
}

pub(super) async fn edit_with_scope(
    app: App,
    key: String,
    id: Uuid,
    scope: Option<(owner_projects::Scope, String)>,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let edit = body
        .map(|Json(edit)| edit)
        .map_err(|_| Error::Invalid("invalid issue edit"));
    let path = scope.as_ref().map_or_else(
        || format!("/v1/issues/{id}"),
        |(_, project)| format!("/v1/projects/{project}/issues/{id}"),
    );
    match app
        .change(move |db| match scope {
            Some((scope, project)) => {
                let project = scope.select(db, &key, &project)?;
                db.edit_issue_in_project(project, id, edit)
            }
            None => db.edit_issue(&key, id, edit),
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

pub(super) async fn move_issue(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<DirectMove>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    let body = body
        .map(|Json(body)| body)
        .map_err(|_| Error::Invalid("invalid issue move"));
    app.change(move |db| db.move_issue(&key, id, body?)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn revoke_claim(
    State(app): State<App>,
    Path((issue, claim)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    app.change(move |db| db.revoke_claim(&key, issue, claim))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResumeIssue {
    base_version: i64,
}

pub(super) async fn resume(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<ResumeIssue>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    let body = body.map_err(|_| Error::Invalid("invalid issue resume"));
    app.change(move |db| db.resume_issue(&key, id, body?.base_version))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn list(
    State(app): State<App>,
    project: Option<Path<String>>,
    scope: Option<Extension<owner_projects::Scope>>,
    headers: HeaderMap,
    query: Result<Query<IssueList>, QueryRejection>,
) -> Result<Json<IssuePage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid issue list query"));
    let project = project.map(|Path(project)| project);
    Ok(Json(
        app.db(move |db| match (scope, project) {
            (Some(Extension(scope)), Some(project)) => {
                let project = scope.select(db, &key, &project)?;
                db.list_project_issues(project, query?)
            }
            (_, project) => db.list_issues(&key, project.as_deref(), query),
        })
        .await?,
    ))
}
