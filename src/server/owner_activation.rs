use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/issues/{id}/activation/{action}", post(take))
        .route(
            "/v1/projects/{project}/issues/{id}/activation/{action}",
            post(take),
        )
}

#[derive(serde::Deserialize)]
struct ActionPath {
    project: Option<String>,
    id: String,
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
        app.change(move |db| {
            db.activate_backlog_reference(&id, &key, project.as_deref(), &action, body)
        })
        .await?,
    ))
}
