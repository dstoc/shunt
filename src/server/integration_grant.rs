use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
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

async fn show(
    State(app): State<App>,
    Path(actor): Path<String>,
    headers: HeaderMap,
) -> Result<Json<GrantView>, ApiError> {
    let key = bearer(&headers)?;
    let actor = super::integration_key::checked_actor(&actor)?;
    Ok(Json(
        app.db(move |db| db.external_project_grant(&key, actor.as_str()))
            .await?,
    ))
}

async fn update(
    State(app): State<App>,
    Path(actor): Path<String>,
    headers: HeaderMap,
    Json(update): Json<Update>,
) -> Result<Json<GrantView>, ApiError> {
    let key = bearer(&headers)?;
    let actor = super::integration_key::checked_actor(&actor)?;
    Ok(Json(
        app.change(move |db| {
            db.set_external_project_grant(&key, actor.as_str(), update.expected, update.grant)
        })
        .await?,
    ))
}
