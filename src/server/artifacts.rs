use super::*;
use crate::artifacts::{ListNames, Receipt, ShowVersions, Upload};
use axum::extract::rejection::QueryRejection;

pub(super) async fn upload(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    Query(meta): Query<Upload>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| db.publish_artifact(&key, issue, checked))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct Name {
    name: String,
}

pub(super) async fn current(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    Query(name): Query<Name>,
    headers: HeaderMap,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.current_artifact(&key, issue, name.name))
            .await?,
    ))
}

pub(super) async fn names(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    headers: HeaderMap,
    query: Result<Query<ListNames>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact list query"));
    let page = app
        .db(move |db| db.artifact_names(&key, issue, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

pub(super) async fn versions(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    headers: HeaderMap,
    query: Result<Query<ShowVersions>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact history query"));
    let page = app
        .db(move |db| db.artifact_versions(&key, issue, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

pub(super) async fn download(
    State(app): State<App>,
    Path((issue, version)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let bytes = app
        .db(move |db| db.artifact_content(&key, issue, version))
        .await?;
    Ok(attachment(bytes))
}

pub(super) fn attachment(bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}
