use super::*;
use crate::artifacts::Receipt;
use crate::artifacts::folder::{CheckedFolder, Entry, Publish};
use axum::{
    extract::{FromRequest, Request},
    response::ErrorResponse,
};

pub(super) async fn upload(
    State(app): State<App>,
    Path(path): Path<issues::OwnerIssuePath>,
    Query(publish): Query<Publish>,
    headers: HeaderMap,
    body: Request,
) -> Result<Json<Receipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let preflight =
        artifacts::preflight_attachment(&app, &key, path.project.as_deref(), &path.id).await?;
    if let Some(scope) = &preflight {
        scope.require_folder().map_err(ApiError::Domain)?;
    }
    publish.validate().map_err(ApiError::Domain)?;
    let bytes = axum::body::Bytes::from_request(body, &()).await?;
    let folder = CheckedFolder::validate(&bytes)
        .map_err(|_| ApiError::Domain(Error::Invalid("invalid folder manifest or content")))?;
    Ok(Json(
        app.change(move |db| match preflight {
            Some(scope) => db.publish_integration_folder(&key, scope, publish, folder),
            None => db.publish_folder(
                &key,
                path.project.as_deref(),
                path.id.as_str(),
                publish,
                folder,
            ),
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct Name {
    name: String,
}

pub(super) async fn current(
    State(app): State<App>,
    Path(path): Path<issues::OwnerIssuePath>,
    Query(name): Query<Name>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    Ok(Json(
        app.db(move |db| {
            db.read_artifacts(&key, actor, path.project.as_deref(), &path.id, |r| {
                r.folder_current(name.name)
            })
        })
        .await?,
    ))
}

pub(super) async fn manifest(
    State(app): State<App>,
    Path(path): Path<artifacts::ArtifactPath>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Vec<Entry>>, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    Ok(Json(
        app.db(move |db| {
            db.read_artifacts(&key, actor, path.project.as_deref(), &path.id, |r| {
                r.folder_manifest(path.version)
            })
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct Member {
    path: String,
}

pub(super) async fn member(
    State(app): State<App>,
    Path(path): Path<artifacts::ArtifactPath>,
    Query(member): Query<Member>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    let bytes = app
        .db(move |db| {
            db.read_artifacts(&key, actor, path.project.as_deref(), &path.id, |r| {
                r.folder_member(path.version, member.path)
            })
        })
        .await?;
    Ok(artifacts::attachment(bytes))
}
