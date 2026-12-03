use super::*;
use crate::artifacts::{Receipt, Upload};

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

#[derive(serde::Deserialize)]
pub(super) struct MemberQuery {
    path: Option<String>,
}
pub(super) async fn review_download(
    State(app): State<App>,
    Query(member): Query<MemberQuery>,
    Path((issue, submission_version, version_id)): Path<(Uuid, i64, Uuid)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let bytes = app
        .db(move |db| {
            db.review_submission_content(
                &key,
                issue,
                SubmittedEvidence {
                    version_id,
                    submission_version,
                },
                member.path,
            )
        })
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
