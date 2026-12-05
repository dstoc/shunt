use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/issues/{id}/activation", get(inspect))
        .route("/v1/issues/{id}/activation/{action}", post(take))
        .route(
            "/v1/projects/{project}/issues/{id}/activation",
            get(inspect),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/activation/{action}",
            post(take),
        )
}

#[derive(serde::Deserialize)]
struct IssuePath {
    project: Option<String>,
    id: Uuid,
}

async fn inspect(
    State(app): State<App>,
    Path(IssuePath { project, id }): Path<IssuePath>,
    headers: HeaderMap,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.activation_workflow(id, &key, project.as_deref()))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
struct ActionPath {
    project: Option<String>,
    id: Uuid,
    action: String,
}

async fn take(
    State(app): State<App>,
    Path(ActionPath {
        project,
        id,
        action,
    }): Path<ActionPath>,
    headers: HeaderMap,
    Json(body): Json<LifecycleAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.activate_backlog(id, &key, project.as_deref(), &action, body))
            .await?,
    ))
}
