use super::*;
use crate::store::usage_export::UsagePage;
use crate::usage_export::ExportUsage;
use axum::extract::rejection::QueryRejection;

pub(super) async fn page(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<ExportUsage>, QueryRejection>,
) -> Result<Json<UsagePage>, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid usage export query"));
    Ok(Json(app.db(move |db| db.usage_page(&key, query)).await?))
}
