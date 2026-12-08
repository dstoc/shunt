use super::*;
use crate::store::shared_runs::{SharedRunDetail, SharedRunPage, SharedUsage};
use axum::extract::rejection::QueryRejection;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/projects/{project}/runs", get(page))
        .route("/v1/projects/{project}/runs/{run}", get(detail))
        .route("/v1/projects/{project}/runs/{run}/usage", get(usage))
}

async fn page(
    State(app): State<App>,
    Path(project): Path<String>,
    headers: HeaderMap,
    query: Result<Query<crate::agent_cli::PageQuery>, QueryRejection>,
) -> Result<Json<SharedRunPage>, ApiError> {
    let key = bearer(&headers)?;
    let cursor = query
        .map(|Query(q)| q.cursor)
        .map_err(|_| Error::Invalid("invalid shared run list query"));
    Ok(Json(
        app.db(move |db| db.shared_run_page(&key, &project, cursor))
            .await?,
    ))
}

async fn detail(
    State(app): State<App>,
    Path((project, run)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<SharedRunDetail>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.shared_run_detail(&key, &project, &run))
            .await?,
    ))
}

async fn usage(
    State(app): State<App>,
    Path((project, run)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<SharedUsage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.shared_usage_detail(&key, &project, &run))
            .await?,
    ))
}
