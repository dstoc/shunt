use super::*;
use crate::artifacts::Receipt;
use crate::artifacts::folder::{CheckedFolder, Entry, Publish};

pub(super) async fn upload(
    State(app): State<App>,
    Path(path): Path<FolderIssue>,
    Query(publish): Query<Publish>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    publish.validate().map_err(ApiError::Domain)?;
    let folder = CheckedFolder::validate(&bytes)
        .map_err(|_| ApiError::Domain(Error::Invalid("invalid folder manifest or content")))?;
    Ok(Json(
        app.change(move |db| {
            db.publish_folder(&key, path.project.as_deref(), path.id, publish, folder)
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct FolderIssue {
    project: Option<String>,
    id: Uuid,
}

#[derive(serde::Deserialize)]
pub(super) struct FolderVersion {
    project: Option<String>,
    id: Uuid,
    version: Uuid,
}

#[derive(serde::Deserialize)]
pub(super) struct Name {
    name: String,
}

pub(super) async fn current(
    State(app): State<App>,
    Path(path): Path<FolderIssue>,
    Query(name): Query<Name>,
    headers: HeaderMap,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.folder_current(&key, path.project.as_deref(), path.id, name.name))
            .await?,
    ))
}

pub(super) async fn manifest(
    State(app): State<App>,
    Path(path): Path<FolderVersion>,
    headers: HeaderMap,
) -> Result<Json<Vec<Entry>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.folder_manifest(&key, path.project.as_deref(), path.id, path.version))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct Member {
    path: String,
}

pub(super) async fn member(
    State(app): State<App>,
    Path(path): Path<FolderVersion>,
    Query(member): Query<Member>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let bytes = app
        .db(move |db| {
            db.folder_member(
                &key,
                path.project.as_deref(),
                path.id,
                path.version,
                member.path,
            )
        })
        .await?;
    Ok(artifacts::attachment(bytes))
}
