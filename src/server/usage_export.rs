use super::*;
use crate::store::usage_export::UsagePage;
use crate::usage_export::{ExportUsage, PATH};
use axum::extract::rejection::QueryRejection;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(PATH, get(page))
        .route("/v1/projects/{project}/runs/usage", get(page))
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
