use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/v1/integration/projects/{project}/issues/{id}/workflow",
            get(workflow),
        )
        .route(
            "/v1/integration/projects/{project}/issues/{id}/transition/{action}",
            post(transition),
        )
}

async fn workflow(
    State(app): State<App>,
    Path((project, issues::BareIssuePath(reference))): Path<(String, issues::BareIssuePath)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let view = app
        .db(move |db| db.qualified_actor_workflow(&project, &reference, &key))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(view)).into_response())
}

async fn transition(
    State(app): State<App>,
    Path((project, issues::BareIssuePath(reference), action)): Path<(
        String,
        issues::BareIssuePath,
        String,
    )>,
    headers: HeaderMap,
    Json(body): Json<shunt::protocol::TakeClaimAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.qualified_actor_action(&project, reference.as_str(), &key, &action, body)
        })
        .await?,
    ))
}
