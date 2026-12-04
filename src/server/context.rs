use super::*;
use crate::owner_context::Put;
use crate::store::context::{
    ContextItemRecord, ContextRevisionReceipt, DeleteContextItem, UpsertContextItem,
    owner::ContextPage,
};
use axum::{extract::rejection::JsonRejection, response::ErrorResponse};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct List {
    cursor: Option<String>,
}

pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<List>,
) -> Result<Json<ContextPage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.owner_context_list(&key, query.cursor.as_deref()))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Show {
    revision: Option<i64>,
}

pub(super) async fn show(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Show>,
) -> Result<Json<ContextItemRecord>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.owner_context_show(&key, item, query.revision))
            .await?,
    ))
}

pub(super) async fn put(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<Put>, JsonRejection>,
) -> Result<Json<ContextRevisionReceipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let Json(body) = body.map_err(|error| (error.status(), "invalid context request body"))?;
    Ok(Json(
        app.change(move |db| {
            db.owner_context_put(
                &key,
                UpsertContextItem {
                    item_id: item,
                    base_revision: body.base_revision,
                    scope: body.item.scope,
                    position: body.item.position,
                    name: body.item.name,
                    payload: body.item.payload,
                },
            )
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delete {
    base_revision: i64,
}

pub(super) async fn delete(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Delete>,
) -> Result<Json<ContextRevisionReceipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.owner_context_delete(
                &key,
                DeleteContextItem {
                    item_id: item,
                    base_revision: query.base_revision,
                },
            )
        })
        .await?,
    ))
}
