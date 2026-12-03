use super::*;
use crate::issue_edit::EditIssue;
use crate::issue_list::{IssueList, IssuePage};
use crate::pending_attempt::{AttemptVersion, PendingAction};
use axum::extract::rejection::{JsonRejection, QueryRejection};

pub(super) async fn edit(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let edit = body
        .map(|Json(edit)| edit)
        .map_err(|_| Error::Invalid("invalid issue edit"));
    match app.change(move |db| db.edit_issue(&key, id, edit)).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(ApiError::Domain(Error::Conflict(reason))) => Ok((
            StatusCode::CONFLICT,
            format!("{reason}. Fetch the current issue with GET /v1/issues/{id}"),
        )
            .into_response()),
        Err(error) => Err(error),
    }
}

pub(super) async fn cancel(
    State(app): State<App>,
    Path(attempt): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    body: Result<Json<AttemptVersion>, JsonRejection>,
) -> Result<Response, ApiError> {
    change_attempt(app, attempt, headers, body, PendingAction::Cancel).await
}

pub(super) async fn resume(
    State(app): State<App>,
    Path(attempt): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    body: Result<Json<AttemptVersion>, JsonRejection>,
) -> Result<Response, ApiError> {
    change_attempt(app, attempt, headers, body, PendingAction::Resume).await
}

async fn change_attempt(
    app: App,
    (issue, run): (Uuid, Uuid),
    headers: HeaderMap,
    body: Result<Json<AttemptVersion>, JsonRejection>,
    action: PendingAction,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let body = body
        .map(|Json(body)| body)
        .map_err(|_| Error::Invalid("invalid attempt change"));
    match app
        .change(move |db| db.change_pending_attempt(&key, issue, run, action, body))
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(ApiError::Domain(Error::Conflict(reason))) => Ok((
            StatusCode::CONFLICT,
            format!("{reason}. Fetch the current issue with GET /v1/issues/{issue}"),
        )
            .into_response()),
        Err(error) => Err(error),
    }
}

pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<IssueList>, QueryRejection>,
) -> Result<Json<IssuePage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid issue list query"));
    Ok(Json(app.db(move |db| db.list_issues(&key, query)).await?))
}
