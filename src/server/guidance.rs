use super::*;
use axum::extract::rejection::JsonRejection;
use axum::response::ErrorResponse;
use serde::Deserialize;

// JSON decoder errors can quote values supplied by the caller.
fn private_json_error(error: JsonRejection) -> (StatusCode, &'static str) {
    (error.status(), "invalid guidance or journal request body")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PromptPage {
    cursor: Option<String>,
}

pub(super) async fn prompts(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<PromptPage>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.prompts(&key, q.cursor.as_deref()))
            .await?,
    ))
}

#[derive(Deserialize)]
pub(super) struct PromptRead {
    revision: Option<i64>,
}
pub(super) async fn prompt(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    h: HeaderMap,
    Query(q): Query<PromptRead>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.prompt(&key, item, q.revision)).await?,
    ))
}
pub(super) async fn edit(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    h: HeaderMap,
    body: Result<Json<EditPrompt>, JsonRejection>,
) -> Result<Json<PromptVersion>, ErrorResponse> {
    let key = bearer(&h)?;
    let Json(edit) = body.map_err(private_json_error)?;
    Ok(Json(
        app.change(move |db| db.edit_prompt(&key, item, edit))
            .await?,
    ))
}
#[derive(Deserialize)]
pub(super) struct OwnerRead {
    #[serde(default)]
    after: i64,
}
pub(super) async fn owner(
    State(app): State<App>,
    Path((revision, state)): Path<(u32, String)>,
    h: HeaderMap,
    Query(q): Query<OwnerRead>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.owner_journal(&key, revision, state.into(), q.after))
            .await?,
    ))
}
#[derive(Deserialize)]
pub(super) struct RunRead {
    execution_id: Uuid,
    #[serde(default)]
    after: i64,
}
pub(super) async fn frozen(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Query(q): Query<RunRead>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.frozen_journal(id, &key, q.execution_id, q.after))
            .await?,
    ))
}
pub(super) async fn append(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    body: Result<Json<JournalAppend>, JsonRejection>,
) -> Result<Json<Value>, ErrorResponse> {
    let key = bearer(&h)?;
    let Json(req) = body.map_err(private_json_error)?;
    Ok(Json(
        app.db(move |db| db.append_journal(id, &key, req)).await?,
    ))
}
