//! Registry-scoped services. Resolved instance paths are hints, never authority.
use super::*;
use crate::deployment::{Id, Registry};
use crate::runner_registration::{Register as RegisterRunner, Registered};
use crate::store::runner_registry::RunnerInfo;
use axum::extract::Request;
use std::collections::BTreeMap;
use tower::ServiceExt;

mod availability;
mod member_keys;
use availability::Session;

#[derive(Clone)]
struct Deployment {
    db: Arc<Mutex<Registry>>,
    keys: Arc<Keys>,
    instances: Arc<BTreeMap<Id, (App, Router)>>,
    sessions: Arc<Mutex<BTreeMap<Uuid, Session>>>,
    backoff_clock: crate::store::runner_backoff::Clock,
}

impl Deployment {
    async fn registry<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Registry, &Keys) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, ApiError> {
        let db = self.db.clone();
        let keys = self.keys.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = db.lock().map_err(|_| ApiError::Internal)?;
            op(&mut db, &keys).map_err(ApiError::Domain)
        })
        .await
        .map_err(|_| ApiError::Internal)?
    }
}

pub(super) fn routes(
    registry: Registry,
    keys: Keys,
    instances: BTreeMap<Id, (App, Router)>,
    backoff_clock: crate::store::runner_backoff::Clock,
) -> Router {
    Router::new()
        .route("/readyz", get(ready))
        .route(crate::deployment::INSTANCES_PATH, get(list_instances))
        .route(crate::member_enrollment::KEYS_PATH, get(member_keys::list))
        .route(
            crate::member_enrollment::KEY_PATH,
            post(member_keys::add)
                .put(member_keys::rotate)
                .delete(member_keys::revoke)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            crate::runner_registration::PATH,
            get(list).post(register).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            crate::runner_registration::KEY_PATH,
            axum::routing::put(rotate_key)
                .delete(revoke_key)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            crate::runner_pickup::PATH,
            get(pickup)
                .put(set_pickup)
                .layer(DefaultBodyLimit::max(256)),
        )
        .route(crate::store::runner_activity::PATH, get(activity))
        .route("/v1/runner/holds", get(holds).post(recover_holds))
        .route(
            "/v1/work-availability",
            post(availability::open).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/runner/declarations/{generation}",
            axum::routing::put(availability::replace).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/agent-launches",
            post(availability::reserve).layer(DefaultBodyLimit::max(1024)),
        )
        .fallback(route_run)
        .with_state(Deployment {
            db: Arc::new(Mutex::new(registry)),
            keys: Arc::new(keys),
            instances: Arc::new(instances),
            sessions: Arc::default(),
            backoff_clock,
        })
}

async fn ready(State(app): State<Deployment>) -> Response {
    let Some((first, _)) = app.instances.values().next() else {
        return super::health::response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let stopped = first.stopped.clone();
    if stopped.is_stopped() {
        return super::health::response(StatusCode::SERVICE_UNAVAILABLE);
    }
    // Probe every request-serving Store and the registry without waiting on a
    // lock or interrupting work. A dispatch hold is not a connectivity error.
    let readable = tokio::task::spawn_blocking(move || {
        app.db
            .try_lock()
            .is_ok_and(|db| db.check_readiness().is_ok())
            && app.instances.values().all(|(instance, _)| {
                instance
                    .store
                    .try_lock()
                    .is_ok_and(|db| db.check_readiness().is_ok())
            })
    });
    let ready = tokio::select! {
        biased;
        _ = stopped.clone().wait() => false,
        result = readable => result.unwrap_or(false) && !stopped.is_stopped(),
    };
    super::health::response(if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    })
}

async fn register(
    State(app): State<Deployment>,
    headers: HeaderMap,
    Json(body): Json<RegisterRunner>,
) -> Result<Json<Registered>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.register_runner(keys, &key, body))
            .await?,
    ))
}

async fn list_instances(
    State(app): State<Deployment>,
    headers: HeaderMap,
) -> Result<Json<Vec<String>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.accessible_instances(keys, &key))
            .await?,
    ))
}

async fn list(
    State(app): State<Deployment>,
    headers: HeaderMap,
) -> Result<Json<Vec<RunnerInfo>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.list_runners(keys, &key))
            .await?,
    ))
}

async fn holds(
    State(app): State<Deployment>,
    headers: HeaderMap,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.stop_holds(keys, &key))
            .await?,
    ))
}

async fn recover_holds(
    State(app): State<Deployment>,
    headers: HeaderMap,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    let key = bearer(&headers)?;
    let instances = app.instances.clone();
    Ok(Json(
        app.registry(move |db, keys| {
            let runner = db.authenticate_runner(keys, &key)?;
            if runner.retired {
                return Err(Error::Unauthorized);
            }
            for id in db.stop_hold_instances(runner)? {
                let (app, _) = instances.get(&id).ok_or(Error::InvalidActivity)?;
                let mut store = app.store.lock().map_err(|_| Error::InvalidActivity)?;
                let holds = store.settled_stop_holds(runner)?;
                if !holds.is_empty() {
                    store.release_startup_holds(runner, &holds)?;
                    app.wake.send_replace(());
                }
            }
            db.stop_holds(keys, &key)
        })
        .await?,
    ))
}

async fn rotate_key(
    State(app): State<Deployment>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_registration::RotateKey>,
) -> Result<Json<crate::runner_registration::KeyStatus>, ApiError> {
    change_runner_key(
        app,
        bearer(&headers)?,
        runner,
        body.generation,
        Some(body.bearer),
    )
    .await
}

async fn revoke_key(
    State(app): State<Deployment>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_registration::RevokeKey>,
) -> Result<Json<crate::runner_registration::KeyStatus>, ApiError> {
    change_runner_key(app, bearer(&headers)?, runner, body.generation, None).await
}

async fn change_runner_key(
    app: Deployment,
    key: String,
    runner: Uuid,
    generation: i64,
    replacement: Option<String>,
) -> Result<Json<crate::runner_registration::KeyStatus>, ApiError> {
    let sessions = app.sessions.clone();
    let instances = app.instances.clone();
    let status = app
        .registry(move |db, keys| {
            let result =
                db.change_runner_key(keys, &key, runner, generation, replacement.as_deref())?;
            // On an exact rotation replay, leave a connected replacement intact.
            let mut sessions = sessions.lock().map_err(|_| Error::InvalidActivity)?;
            if sessions
                .get(&runner)
                .is_some_and(|session| session.credential_generation == generation)
            {
                availability::clear_projections(&instances, runner)?;
                sessions.remove(&runner);
            }
            Ok(result)
        })
        .await?;
    Ok(Json(status))
}

async fn pickup(
    State(app): State<Deployment>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<crate::runner_pickup::PickupStatus>, ApiError> {
    let key = bearer(&headers)?;
    let clock = app.backoff_clock;
    Ok(Json(
        app.registry(move |db, keys| db.runner_pickup(keys, &key, runner, clock.now()))
            .await?,
    ))
}

async fn set_pickup(
    State(app): State<Deployment>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_pickup::SetPickup>,
) -> Result<Json<crate::runner_pickup::Pickup>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.registry(move |db, keys| db.set_runner_pickup(keys, &key, runner, body))
            .await?,
    ))
}

async fn activity(
    State(app): State<Deployment>,
    Query(query): Query<RunnerActivityQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let page = app
        .registry(move |db, keys| db.runner_activity(keys, &key, query.after.as_deref()))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

async fn route_run(State(app): State<Deployment>, req: Request) -> Result<Response, ApiError> {
    let path = req.uri().path();
    if !path.starts_with("/v1/") {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let Ok(key) = bearer(req.headers()) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let instance = if let Some(run) = app.keys.deployment_run_id(&key) {
        app.registry(move |db, _| db.locate_run(run, None)).await?
    } else if Kind::of(&key) == Some(Kind::Runner)
        && let Some((run, "ownership")) = path
            .strip_prefix("/v1/runs/")
            .and_then(|p| p.split_once('/'))
        && let Ok(run) = run.parse()
    {
        app.registry(move |db, keys| db.locate_stop(keys, &key, run))
            .await?
    } else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let Some(instance) = instance else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut hints = req
        .headers()
        .get_all(crate::deployment::EXPECT_RUN_INSTANCE)
        .iter();
    if let Some(expected) = hints.next() {
        let checked = expected
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Id>().ok());
        if hints.next().is_some() || checked.as_ref() != Some(&instance) {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
    }
    let Some((_, router)) = app.instances.get(&instance) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // The selected instance still authenticates/authorizes the original
    // request against its own run, execution, claim, and restore state.
    match router.clone().oneshot(req).await {
        Ok(response) => Ok(response),
        Err(infallible) => match infallible {},
    }
}
