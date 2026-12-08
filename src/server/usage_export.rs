use super::*;
use crate::store::{shared_runs::SharedUsagePage, usage_export::UsagePage};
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

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ExportPage {
    Private(UsagePage),
    Shared(SharedUsagePage),
}

async fn page(
    State(app): State<App>,
    headers: HeaderMap,
    project: Option<Path<String>>,
    query: Result<Query<ExportUsage>, QueryRejection>,
) -> Result<Json<ExportPage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid usage export query"));
    let project = project.map(|Path(id)| id);
    Ok(Json(
        app.db(move |db| {
            if crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Integration) {
                let project = project.ok_or(Error::Unauthorized)?;
                db.shared_usage_page(&key, &project, query)
                    .map(ExportPage::Shared)
            } else {
                db.usage_page(&key, project.as_deref(), query)
                    .map(ExportPage::Private)
            }
        })
        .await?,
    ))
}

async fn run_usage(
    State(app): State<App>,
    Path(path): Path<IssueRun>,
    headers: HeaderMap,
) -> Result<Json<crate::store::IssueUsage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.run_usage(&key, path.project.as_deref(), path.id.as_str(), path.run))
            .await?,
    ))
}
