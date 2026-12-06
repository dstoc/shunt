use super::*;
use crate::owner_journal::{Append, Rewrite};
use crate::store::journals::{JournalWriteReceipt, owner::JournalPage};
use axum::{extract::rejection::JsonRejection, response::ErrorResponse};

fn private_json_error(error: JsonRejection) -> (StatusCode, &'static str) {
    (error.status(), "invalid journal request body")
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Show {
    version: Option<i64>,
}

pub(super) async fn show(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
    Query(query): Query<Show>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| match query.version {
            Some(version) => Ok(json!(
                db.owner_journal_version(&key, &project, state, version)?
            )),
            None => Ok(json!(db.owner_live_journal(&key, &project, state)?)),
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    cursor: Option<String>,
}

pub(super) async fn history(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
    Query(query): Query<History>,
) -> Result<Json<JournalPage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.owner_journal_history(&key, &project, state, query.cursor.as_deref()))
            .await?,
    ))
}

pub(super) async fn append(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
    body: Result<Json<Append>, JsonRejection>,
) -> Result<Json<JournalWriteReceipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let Json(body) = body.map_err(private_json_error)?;
    Ok(Json(
        app.change(move |db| {
            db.owner_append_journal(&key, &project, state, body.request_id, body.entry)
        })
        .await?,
    ))
}

pub(super) async fn rewrite(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
    body: Result<Json<Rewrite>, JsonRejection>,
) -> Result<Json<JournalWriteReceipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let Json(body) = body.map_err(private_json_error)?;
    Ok(Json(
        app.change(move |db| {
            db.owner_rewrite_journal(
                &key,
                &project,
                state,
                body.request_id,
                body.base_version,
                body.body,
            )
        })
        .await?,
    ))
}
