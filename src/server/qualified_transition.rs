use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        "/v1/integration/projects/{project}/issues/{id}/transition/{action}",
        post(transition),
    )
}

async fn transition(
    State(app): State<App>,
    Path((project, id, action)): Path<(String, Uuid, String)>,
    headers: HeaderMap,
    Json(body): Json<shunt::protocol::TakeClaimAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.qualified_actor_action(&project, id, &key, &action, body))
            .await?,
    ))
}
