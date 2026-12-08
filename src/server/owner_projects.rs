//! Owner project and project-qualified issue routes.
use super::*;
use crate::issue_edit::EditIssue;
use crate::project_pause::{
    CreateProject, PROJECT_BODY_LIMIT, PROJECTS, ProjectPage, ProjectRecord,
};
use axum::extract::rejection::JsonRejection;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            PROJECTS,
            get(list)
                .post(create_project)
                .layer(DefaultBodyLimit::max(PROJECT_BODY_LIMIT)),
        )
        .route(
            "/v1/projects/{project}/default-workflow",
            put(set_project_default_workflow),
        )
        .route("/v1/projects/{project}/archive", put(set_project_archived))
        .route(
            "/v1/projects/{project}/pickup",
            get(project_pickup).put(set_project_pickup),
        )
        .route(
            "/v1/projects/{project}/issues",
            get(issues::list).post(create),
        )
        .route(
            "/v1/projects/{project}/issues/{id}",
            get(detail).patch(edit),
        )
        .route("/v1/projects/{project}/issues/{id}/review", post(review))
        .route("/v1/projects/{project}/issues/{id}/workflow", get(workflow))
        .route(
            "/v1/projects/{project}/issues/{id}/comments",
            get(comments::list_selected)
                .post(comments::append_selected)
                .layer(DefaultBodyLimit::max(comments::BODY_LIMIT)),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/comments/{comment}",
            axum::routing::patch(comments::edit_selected)
                .layer(DefaultBodyLimit::max(comments::BODY_LIMIT)),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/comments/{comment}/history",
            get(comments::history_selected),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/artifacts",
            get(artifacts::find_version)
                .post(artifacts::upload_selected)
                .layer(DefaultBodyLimit::max(crate::artifacts::LIMIT)),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/artifacts/names",
            get(artifacts::names),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/artifacts/versions",
            get(artifacts::versions),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/artifacts/reaffirm",
            post(artifacts::reaffirm_selected).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/artifacts/{version}",
            get(artifacts::download),
        )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectQuery {
    selector: Option<String>,
    after: Option<String>,
}

async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<ProjectPage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            db.owner_projects(&key, query.selector.as_deref(), query.after.as_deref())
        })
        .await?,
    ))
}

async fn create_project(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<CreateProject>,
) -> Result<Json<ProjectRecord>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.owner_create_project(&key, body))
            .await?,
    ))
}

async fn detail(
    State(app): State<App>,
    Path((project, reference)): Path<(String, String)>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    if let Some(actor) = issue_actor(actor)? {
        let view = app
            .db(move |db| db.show_project_issue_for_agent(&key, actor, &project, &reference))
            .await?;
        return Ok(Json(view).into_response());
    }
    if project == crate::store::AUTO_PROJECT_ID {
        return Err(ApiError::Domain(Error::Unauthorized));
    }
    if Kind::of(&key) == Some(Kind::Integration) {
        let view = app
            .db(move |db| db.show_project_issue_for_integration(&key, &project, &reference))
            .await?;
        return Ok(Json(view).into_response());
    }
    let view = app
        .db(move |db| db.show_project_issue(&key, &project, &reference))
        .await?;
    Ok(Json(view).into_response())
}

async fn workflow(
    State(app): State<App>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<ExternalWorkflow>, ApiError> {
    let key = bearer(&headers)?;
    app.refresh_direct_issue_route(&project, &id, &key).await?;
    Ok(Json(
        app.db(move |db| db.owner_actions(&id, &key, Some(&project)))
            .await?,
    ))
}

async fn edit(
    State(app): State<App>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    issues::edit_with_scope(app, key, id, Some(project), body).await
}

async fn review(
    State(app): State<App>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Review>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    app.change(move |db| db.review_in_scope(&key, Some(&project), id.as_str(), body))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
