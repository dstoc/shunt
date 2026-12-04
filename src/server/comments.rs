use super::*;
use crate::issue_comments::{AppendComment, ListComments};
use axum::extract::rejection::{JsonRejection, QueryRejection};

pub(super) async fn append(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
    body: Result<Json<AppendComment>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    let request = body
        .map(|Json(value)| value)
        .map_err(|_| Error::Invalid("invalid comment request"));
    match app
        .change(move |db| match actor {
            Some(scope) => db.append_agent_comment(&key, scope, id, request),
            None => db.append_comment(&key, id, request),
        })
        .await
    {
        Ok(receipt) => Ok(Json(receipt).into_response()),
        Err(ApiError::Domain(Error::Conflict("stale issue version"))) => {
            let scope_hint = if actor.is_some() {
                " with the same run_id and execution_id query parameters"
            } else {
                ""
            };
            Ok((
                StatusCode::CONFLICT,
                format!("stale issue version. Fetch the current issue with GET /v1/issues/{id}{scope_hint}"),
            ).into_response())
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn list(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    query: Result<Query<ListComments>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(value)| value)
        .map_err(|_| Error::Invalid("invalid comment list query"));
    let page = app.db(move |db| db.list_comments(&key, id, query)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}
