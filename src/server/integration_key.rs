use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        crate::integration_key::PATH,
        get(show_integration_key)
            .put(change_integration_key)
            .layer(DefaultBodyLimit::max(4096)),
    )
}

async fn show_integration_key(
    State(app): State<App>,
    Path(actor): Path<String>,
    headers: HeaderMap,
) -> Result<Json<crate::integration_key::KeyView>, ApiError> {
    let key = bearer(&headers)?;
    let actor = checked_actor(&actor)?;
    Ok(Json(
        app.db(move |db| db.integration_key(&key, actor.as_str()))
            .await?,
    ))
}

async fn change_integration_key(
    State(app): State<App>,
    Path(actor): Path<String>,
    headers: HeaderMap,
    Json(update): Json<crate::integration_key::Change>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = checked_actor(&actor)?;
    let mutation = app
        .change(move |db| db.change_integration_key(&key, actor.as_str(), update))
        .await?;
    let mut response = Json(mutation).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

pub(super) fn checked_actor(actor: &str) -> Result<crate::integration_key::ActorName, ApiError> {
    crate::integration_key::ActorName::parse(actor).map_err(|e| ApiError::Domain(Error::Invalid(e)))
}
