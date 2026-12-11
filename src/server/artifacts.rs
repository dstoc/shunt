use super::*;
use crate::artifacts::{
    CheckUpload, FindVersion, ListNames, Reaffirm, Receipt, ShowVersions, Upload, Version,
};
use crate::store::artifacts::AttachmentAuthority;
use axum::{
    extract::{FromRequest, Request, rejection::QueryRejection},
    response::ErrorResponse,
};

pub(super) async fn upload(
    State(app): State<App>,
    Path(issue): Path<Uuid>,
    Query(meta): Query<Upload>,
    headers: HeaderMap,
    body: Request,
) -> Result<Json<Receipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    if crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Integration) {
        return Err(ApiError::Domain(Error::Unauthorized).into());
    }
    if meta.project.is_some() {
        return Err(ApiError::Domain(Error::Invalid(
            "owner upload selects the project in its path",
        ))
        .into());
    }
    let bytes = axum::body::Bytes::from_request(body, &()).await?;
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| db.publish_artifact(&key, issue, checked))
            .await?,
    ))
}

pub(super) async fn upload_for_agent(
    State(app): State<App>,
    Path((run, execution, issues::BareIssuePath(issue))): Path<(Uuid, Uuid, issues::BareIssuePath)>,
    Query(mut meta): Query<Upload>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    let selected = meta.project.take();
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| {
            db.publish_artifact_for_agent_reference(
                run,
                &key,
                execution,
                (&issue, selected.as_deref()),
                checked,
            )
        })
        .await?,
    ))
}

pub(super) async fn upload_selected(
    State(app): State<App>,
    Path((project, issue)): Path<(String, String)>,
    Query(meta): Query<Upload>,
    headers: HeaderMap,
    body: Request,
) -> Result<Json<Receipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let preflight = preflight_attachment(&app, &key, Some(&project), &issue).await?;
    if meta.project.is_some() {
        return Err(
            ApiError::Domain(Error::Invalid("upload selects the project in its path")).into(),
        );
    }
    let bytes = axum::body::Bytes::from_request(body, &()).await?;
    let checked = meta.check(bytes).map_err(ApiError::Domain)?;
    Ok(Json(
        app.change(move |db| match preflight {
            Some(scope) => db.publish_integration_artifact(&key, scope, checked),
            None => db.publish_artifact_in_scope(&key, Some(&project), issue.as_str(), checked),
        })
        .await?,
    ))
}

// Authenticate before extracting the bounded request body. The database
// snapshot and mutex are released before reading bytes from the client.
pub(super) async fn preflight_attachment(
    app: &App,
    key: &str,
    project: Option<&str>,
    issue: &str,
) -> Result<Option<AttachmentAuthority>, ApiError> {
    if crate::api_key::Kind::of(key) != Some(crate::api_key::Kind::Integration) {
        return Ok(None);
    }
    let project = project
        .ok_or(ApiError::Domain(Error::Unauthorized))?
        .to_owned();
    let (key, issue) = (key.to_owned(), issue.to_owned());
    app.db(move |db| db.preflight_integration_attachment(&key, &project, &issue))
        .await
        .map(Some)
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
    Path((project, issue)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Reaffirm>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.reaffirm_artifact_in_scope(&key, Some(&project), issue.as_str(), body)
        })
        .await?,
    ))
}

pub(super) async fn find_version(
    State(app): State<App>,
    Path(issues::OwnerIssuePath { project, id }): Path<issues::OwnerIssuePath>,
    Query(query): Query<FindVersion>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
) -> Result<Json<Version>, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    Ok(Json(
        app.db(move |db| {
            db.read_artifacts(&key, actor, project.as_deref(), &id, |r| {
                r.find_artifact_version(&query.name, query.version)
            })
        })
        .await?,
    ))
}

pub(super) async fn names(
    State(app): State<App>,
    Path(issues::OwnerIssuePath { project, id }): Path<issues::OwnerIssuePath>,
    headers: HeaderMap,
    query: Result<Query<ListNames>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact list query"));
    let actor = match &query {
        Ok(q) => issue_scope(q.run_id, q.execution_id)?,
        Err(_) => None,
    };
    let page = app
        .db(move |db| {
            db.read_artifacts(&key, actor, project.as_deref(), &id, |r| {
                r.artifact_names(query)
            })
        })
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

pub(super) async fn versions(
    State(app): State<App>,
    Path(issues::OwnerIssuePath { project, id }): Path<issues::OwnerIssuePath>,
    headers: HeaderMap,
    query: Result<Query<ShowVersions>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid artifact history query"));
    let actor = match &query {
        Ok(q) => issue_scope(q.run_id, q.execution_id)?,
        Err(_) => None,
    };
    let page = app
        .db(move |db| {
            db.read_artifacts(&key, actor, project.as_deref(), &id, |r| {
                r.artifact_versions(query)
            })
        })
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

#[derive(serde::Deserialize)]
#[serde(try_from = "ArtifactPathParams")]
pub(super) struct ArtifactPath {
    pub(super) project: Option<String>,
    pub(super) id: String,
    pub(super) version: Uuid,
}

#[derive(serde::Deserialize)]
struct ArtifactPathParams {
    project: Option<String>,
    id: String,
    version: Uuid,
}

impl TryFrom<ArtifactPathParams> for ArtifactPath {
    type Error = &'static str;

    fn try_from(path: ArtifactPathParams) -> Result<Self, Self::Error> {
        issues::require_legacy_issue_uuid(path.project.as_deref(), &path.id)?;
        Ok(Self {
            project: path.project,
            id: path.id,
            version: path.version,
        })
    }
}

pub(super) async fn download(
    State(app): State<App>,
    Path(ArtifactPath {
        project,
        id,
        version,
    }): Path<ArtifactPath>,
    actor: Result<Query<IssueActor>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    let bytes = app
        .db(move |db| {
            db.read_artifacts(&key, actor, project.as_deref(), &id, |r| {
                r.artifact_content(version)
            })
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
