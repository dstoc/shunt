use super::*;

pub(super) fn response(status: StatusCode) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

pub(super) async fn live() -> Response {
    response(StatusCode::OK)
}

pub(super) async fn ready(State(app): State<App>) -> Response {
    if app.stopped.is_stopped() {
        return response(StatusCode::SERVICE_UNAVAILABLE);
    }
    // Check the same connection used for requests. A probe must not queue a
    // blocking worker behind an unavailable store after the caller times out.
    let store = app.store;
    let readable = tokio::task::spawn_blocking(move || {
        store
            .try_lock()
            .is_ok_and(|db| db.check_readiness().is_ok())
    });
    let stopped = app.stopped.clone();
    let ready = tokio::select! {
        biased;
        _ = stopped.wait() => false,
        result = readable => result.unwrap_or(false) && !app.stopped.is_stopped(),
    };
    response(if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    })
}

pub(super) async fn server_info(
    State(app): State<App>,
    h: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&h)?;
    app.db(move |db| db.check_integration_key(&key)).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"version": env!("CARGO_PKG_VERSION")})),
    )
        .into_response())
}
