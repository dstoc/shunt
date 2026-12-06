use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::HeaderMap,
    routing::get,
};

use super::{ApiError, App, bearer};
use crate::integration_grant::{GrantView, MAX_BODY, PATH, Update};

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        PATH,
        get(show).put(update).layer(DefaultBodyLimit::max(MAX_BODY)),
    )
}

async fn show(State(app): State<App>, headers: HeaderMap) -> Result<Json<GrantView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.external_project_grant(&key)).await?,
    ))
}

async fn update(
    State(app): State<App>,
    headers: HeaderMap,
    Json(update): Json<Update>,
) -> Result<Json<GrantView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.set_external_project_grant(&key, update.expected, update.grant))
            .await?,
    ))
}
