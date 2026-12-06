use super::*;
use crate::{
    member_enrollment::{Fingerprint, KeyName, KeyView, Revoke, Rotate},
    store::member_keys::Mutation,
};

pub(super) async fn list(
    State(app): State<Deployment>,
    headers: HeaderMap,
) -> Result<Json<Vec<KeyView>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.member_keys(keys, &key))
            .await?,
    ))
}

fn name(raw: String) -> Result<KeyName, ApiError> {
    KeyName::new(raw).map_err(|e| ApiError::Domain(Error::Invalid(e)))
}

pub(super) async fn add(
    State(app): State<Deployment>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Fingerprint>,
) -> Result<Json<KeyView>, ApiError> {
    let (key, name) = (bearer(&headers)?, name(raw)?);
    Ok(Json(
        app.registry(move |db, keys| {
            db.change_member_key(keys, &key, name, Mutation::Add(&body.fingerprint))
        })
        .await?,
    ))
}

pub(super) async fn rotate(
    State(app): State<Deployment>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Rotate>,
) -> Result<Json<KeyView>, ApiError> {
    let (key, name) = (bearer(&headers)?, name(raw)?);
    Ok(Json(
        app.registry(move |db, keys| {
            db.change_member_key(
                keys,
                &key,
                name,
                Mutation::Rotate {
                    generation: body.generation,
                    proof: &body.fingerprint,
                },
            )
        })
        .await?,
    ))
}

pub(super) async fn revoke(
    State(app): State<Deployment>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Revoke>,
) -> Result<Json<KeyView>, ApiError> {
    let (key, name) = (bearer(&headers)?, name(raw)?);
    Ok(Json(
        app.registry(move |db, keys| {
            db.change_member_key(
                keys,
                &key,
                name,
                Mutation::Revoke {
                    generation: body.generation,
                },
            )
        })
        .await?,
    ))
}
