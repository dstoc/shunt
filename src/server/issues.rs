use super::*;
use crate::issue_list::{IssueList, IssuePage};
use axum::extract::rejection::QueryRejection;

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
