use super::*;
use crate::artifacts::{FindVersion, ListNames, Reaffirm, Receipt, ShowVersions, Upload, Version};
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

pub(super) async fn upload_for_agent(
    State(app): State<App>,
    Path((run, execution, issue)): Path<(Uuid, Uuid, Uuid)>,
    Query(meta): Query<Upload>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| db.publish_artifact_for_agent(run, &key, execution, issue, checked))
            .await?,
    ))
}

pub(super) async fn upload_selected(
    State(app): State<App>,
    Path((project, issue)): Path<(String, Uuid)>,
    Query(meta): Query<Upload>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| db.publish_artifact_in_scope(&key, Some(&project), issue, checked))
            .await?,
    ))
}

pub(super) async fn reaffirm(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Reaffirm>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.reaffirm_artifact(&key, issue, body))
            .await?,
    ))
}

pub(super) async fn reaffirm_selected(
    State(app): State<App>,
    Path((project, issue)): Path<(String, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<Reaffirm>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.reaffirm_artifact_in_scope(&key, Some(&project), issue, body))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct ArtifactMetadataPath {
    project: Option<String>,
    id: Uuid,
}

pub(super) async fn find_version(
    State(app): State<App>,
    Path(ArtifactMetadataPath { project, id }): Path<ArtifactMetadataPath>,
    Query(query): Query<FindVersion>,
    headers: HeaderMap,
) -> Result<Json<Version>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            db.find_artifact_version(&key, project.as_deref(), id, &query.name, query.version)
        })
        .await?,
    ))
}

pub(super) async fn names(
    State(app): State<App>,
    Path(ArtifactMetadataPath { project, id }): Path<ArtifactMetadataPath>,
    headers: HeaderMap,
    query: Result<Query<ListNames>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact list query"));
    let page = app
        .db(move |db| db.artifact_names(&key, project.as_deref(), id, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

pub(super) async fn versions(
    State(app): State<App>,
    Path(ArtifactMetadataPath { project, id }): Path<ArtifactMetadataPath>,
    headers: HeaderMap,
    query: Result<Query<ShowVersions>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact history query"));
    let page = app
        .db(move |db| db.artifact_versions(&key, project.as_deref(), id, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

#[derive(serde::Deserialize)]
pub(super) struct ArtifactPath {
    project: Option<String>,
    id: Uuid,
    version: Uuid,
}

pub(super) async fn download(
    State(app): State<App>,
    Path(ArtifactPath {
        project,
        id,
        version,
    }): Path<ArtifactPath>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let bytes = app
        .db(move |db| db.artifact_content(&key, project.as_deref(), id, version))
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
