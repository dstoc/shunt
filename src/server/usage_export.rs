use super::*;
use crate::store::usage_export::UsagePage;
use crate::usage_export::{ExportUsage, PATH};
use axum::extract::rejection::QueryRejection;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(PATH, get(page))
        .route("/v1/projects/{project}/runs/usage", get(page))
        .route("/v1/issues/{id}/runs/{run}/usage", get(run_usage))
        .route(
            "/v1/projects/{project}/issues/{id}/runs/{run}/usage",
            get(run_usage),
        )
}

async fn page(
    State(app): State<App>,
    headers: HeaderMap,
    project: Option<Path<String>>,
    query: Result<Query<ExportUsage>, QueryRejection>,
) -> Result<Json<UsagePage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid usage export query"));
    let project = project.map(|Path(id)| id);
    Ok(Json(
        app.db(move |db| db.usage_page(&key, project.as_deref(), query))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
struct IssueRun {
    project: Option<String>,
    id: Uuid,
    run: Uuid,
}

async fn run_usage(
    State(app): State<App>,
    Path(path): Path<IssueRun>,
    headers: HeaderMap,
) -> Result<Json<crate::store::IssueUsage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.run_usage(&key, path.project.as_deref(), path.id, path.run))
            .await?,
    ))
}
