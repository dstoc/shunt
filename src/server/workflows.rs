use super::*;
use shunt::workflow::{DefinitionInput, NamedDefinition};

pub(super) async fn read(
    State(app): State<App>,
    Path(workflow_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<NamedDefinition>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.owner_definition(&key, workflow_id))
            .await?,
    ))
}

pub(super) async fn create(
    State(app): State<App>,
    Path(workflow_id): Path<String>,
    headers: HeaderMap,
    Json(definition): Json<DefinitionInput>,
) -> Result<Json<NamedDefinition>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.create_definition(&key, workflow_id, definition))
            .await?,
    ))
}
