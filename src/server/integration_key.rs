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
    headers: HeaderMap,
) -> Result<Json<crate::integration_key::KeyView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(app.db(move |db| db.integration_key(&key)).await?))
}

async fn change_integration_key(
    State(app): State<App>,
    headers: HeaderMap,
    Json(update): Json<crate::integration_key::Change>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let mutation = app
        .change(move |db| db.change_integration_key(&key, update))
        .await?;
    let mut response = Json(mutation).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}
