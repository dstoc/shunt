use super::*;
use crate::owner_context::{ITEMS, PUT_LIMIT, Put, SHARED_ITEMS};
use crate::store::context::{
    ContextItemRecord, ContextRevisionReceipt, DeleteContextItem, UpsertContextItem,
    owner::ContextPage,
};
use axum::{extract::rejection::JsonRejection, response::ErrorResponse};

pub(super) fn routes() -> Router<App> {
    let item = get(show)
        .delete(delete)
        .merge(axum::routing::put(put).layer(DefaultBodyLimit::max(PUT_LIMIT)));
    Router::new()
        .route(ITEMS, get(list))
        .route(SHARED_ITEMS, get(list_shared))
        .route("/v1/context/shared/items/{item}", get(show_shared))
        .route("/v1/projects/{project}/context/items", get(list))
        .route("/v1/context/items/{item}", get(show))
        .route("/v1/projects/{project}/context/items/{item}", item)
}

#[derive(serde::Deserialize)]
struct ItemPath {
    project: Option<String>,
    item: Uuid,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct List {
    cursor: Option<String>,
}

async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    project: Option<Path<String>>,
    Query(query): Query<List>,
) -> Result<Json<ContextPage>, ApiError> {
    let key = bearer(&headers)?;
    let project = project.map(|Path(id)| id);
    Ok(Json(
        app.db(move |db| db.owner_context_list(&key, project.as_deref(), query.cursor.as_deref()))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Show {
    revision: Option<i64>,
}

async fn show(
    State(app): State<App>,
    Path(ItemPath { project, item }): Path<ItemPath>,
    headers: HeaderMap,
    Query(query): Query<Show>,
) -> Result<Json<ContextItemRecord>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.owner_context_show(&key, project.as_deref(), item, query.revision))
            .await?,
    ))
}

async fn list_shared(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<List>,
) -> Result<Json<ContextPage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.shared_context_list(&key, query.cursor.as_deref()))
            .await?,
    ))
}

async fn show_shared(
    State(app): State<App>,
    Path(item): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<Show>,
) -> Result<Json<ContextItemRecord>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.shared_context_show(&key, item, query.revision))
            .await?,
    ))
}

async fn put(
    State(app): State<App>,
    Path(ItemPath { project, item }): Path<ItemPath>,
    headers: HeaderMap,
    body: Result<Json<Put>, JsonRejection>,
) -> Result<Json<ContextRevisionReceipt>, ErrorResponse> {
    let key = bearer(&headers)?;
    let Json(body) = body.map_err(|error| (error.status(), "invalid context request body"))?;
    Ok(Json(
        app.change(move |db| {
            db.owner_context_put(
                &key,
                project.as_deref(),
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

async fn delete(
    State(app): State<App>,
    Path(ItemPath { project, item }): Path<ItemPath>,
    headers: HeaderMap,
    Query(query): Query<Delete>,
) -> Result<Json<ContextRevisionReceipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.owner_context_delete(
                &key,
                project.as_deref(),
                DeleteContextItem {
                    item_id: item,
                    base_revision: query.base_revision,
                },
            )
        })
        .await?,
    ))
}
