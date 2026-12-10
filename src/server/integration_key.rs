use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(crate::integration_key::COLLECTION, get(list))
        .route(
            crate::integration_key::PATH,
            get(show_integration_key)
                .put(change_integration_key)
                .layer(DefaultBodyLimit::max(4096)),
        )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    after: Option<String>,
}

async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<crate::integration_key::IntegrationPage>, ApiError> {
    let key = bearer(&headers)?;
    let Query(query) =
        query.map_err(|_| ApiError::Domain(Error::Invalid("invalid integration list query")))?;
    Ok(Json(
        app.db(move |db| db.integration_list(&key, query.after.as_deref()))
            .await?,
    ))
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
