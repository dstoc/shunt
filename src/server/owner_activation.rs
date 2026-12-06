use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/issues/{id}/activation/{action}", post(take))
        .route(
            "/v1/projects/{project}/issues/{id}/activation/{action}",
            post(take),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/transition/{action}",
            post(configured),
        )
}

async fn configured(
    State(app): State<App>,
    Path((project, id, action)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(body): Json<LifecycleAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    app.refresh_direct_issue_route(&project, &id, &key).await?;
    Ok(Json(
        app.change(move |db| db.direct_workflow_action(&id, &key, &project, &action, body))
            .await?,
    ))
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
