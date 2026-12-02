use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::Value;
use shunt::protocol::*;
use shunt::routing::ModelEffort;
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    auth::Keys,
    store::{Error, Store},
};

#[derive(clap::Args)]
pub struct Options {
    #[arg(long)]
    database: PathBuf,
    #[arg(long, default_value = "127.0.0.1:3000")]
    listen: SocketAddr,
    /// Absolute path available to the local executor.
    #[arg(long)]
    repository: PathBuf,
    /// Branch, HEAD, or full commit ID. Named refs resolve on this host at startup.
    /// The frozen commit must remain reachable in a fresh executor clone.
    #[arg(long)]
    revision: String,
    #[arg(long, default_value = "")]
    guidance: String,
}

pub async fn serve(o: Options) -> anyhow::Result<()> {
    ensure!(
        o.listen.ip().is_loopback(),
        "the tracer requires a loopback listen address"
    );
    ensure!(
        o.repository.is_absolute(),
        "repository path must be absolute"
    );
    ensure!(
        !o.revision.is_empty() && o.revision.len() <= 1024 && o.guidance.len() <= 8192,
        "invalid launch configuration"
    );
    let external = match std::env::var("SHUNT_EXTERNAL_KEY") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => anyhow::bail!("SHUNT_EXTERNAL_KEY must be valid UTF-8"),
    };
    let keys = Keys::new(
        &crate::secret("SHUNT_SERVER_SEED")?,
        &crate::secret("SHUNT_USER_KEY")?,
        &crate::secret("SHUNT_RUNNER_KEY")?,
        external.as_deref(),
    )?;
    // An unavailable configured ref holds new work. Existing assignments and
    // history use the snapshots already stored in SQLite.
    let repository = Repository::local(o.repository, o.revision).map_err(|e| e.to_string());
    if let Err(reason) = &repository {
        eprintln!("new assignments held: {reason}");
    }
    let store = Store::open(&o.database, keys, repository, o.guidance)?;
    let app = App {
        store: Arc::new(Mutex::new(store)),
        wake: watch::channel(()).0,
    };
    let timer = app.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            match timer.db(Store::tick).await {
                Ok(true) => {
                    timer.wake.send_replace(());
                }
                Ok(false) => (),
                Err(_) => eprintln!("recovery sweep failed; retrying"),
            }
        }
    });
    let routes = Router::new()
        .route("/v1/issues", post(create))
        .route("/v1/issues/{id}", get(show))
        .route("/v1/issues/{id}/workflow", get(external_workflow))
        .route("/v1/issues/{id}/workflow/complete", post(external_complete))
        .route("/v1/runs/{id}/workflow", get(run_workflow))
        .route("/v1/runs/{id}/workflow/complete", post(run_complete))
        .route("/v1/assignments", get(assignments))
        .route("/v1/runner/holds", get(holds))
        .route("/v1/runs/{id}/ownership", post(ownership))
        .route("/v1/runs/{id}/start", post(start))
        .route("/v1/runs/{id}/launch", get(launch))
        .route("/v1/runs/{id}/logs", post(log))
        .route("/v1/runs/{id}/finish", post(finish))
        .layer(DefaultBodyLimit::max(512 * 1024))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(o.listen)
        .await
        .context("bind Shunt server")?;
    println!("http://{}", listener.local_addr()?);
    std::io::stdout().flush()?;
    axum::serve(listener, routes).await?;
    Ok(())
}

#[derive(Clone)]
struct App {
    store: Arc<Mutex<Store>>,
    wake: watch::Sender<()>,
}

impl App {
    async fn db<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, ApiError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut lock = store.lock().map_err(|_| ApiError::Internal)?;
            op(&mut lock).map_err(ApiError::Domain)
        })
        .await
        .map_err(|_| ApiError::Internal)?
    }
}

enum ApiError {
    Domain(Error),
    Internal,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, message) = match self {
            Self::Domain(e) => {
                let code = match e {
                    Error::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
                    Error::Missing => StatusCode::NOT_FOUND,
                    Error::Conflict(_) => StatusCode::CONFLICT,
                    Error::Unauthorized => StatusCode::FORBIDDEN,
                    Error::Database(_) | Error::Json(_) => StatusCode::INTERNAL_SERVER_ERROR,
                };
                (code, e.to_string())
            }
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database worker unavailable".into(),
            ),
        };
        (code, message).into_response()
    }
}

fn bearer(headers: &HeaderMap) -> Result<String, ApiError> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
        .ok_or(ApiError::Domain(Error::Unauthorized))
}

async fn create(
    State(app): State<App>,
    h: HeaderMap,
    Json(req): Json<CreateIssue>,
) -> Result<Json<Created>, ApiError> {
    let key = bearer(&h)?;
    let result = app.db(move |db| db.create(&key, req)).await?;
    app.wake.send_replace(());
    Ok(Json(result))
}

async fn show(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.show(&key, id)).await?))
}

#[derive(Deserialize)]
struct Capacity {
    model: String,
    effort: String,
    slots: u32,
}

async fn assignments(
    State(app): State<App>,
    Query(cap): Query<Capacity>,
    h: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&h)?;
    let authentication = key.clone();
    app.db(move |db| db.runner(&authentication)).await?;
    if (cap.model.as_str(), cap.effort.as_str(), cap.slots)
        != (FIXED_CHOICE.model, FIXED_CHOICE.effort, 1)
    {
        return Err(ApiError::Domain(Error::Invalid(
            "unsupported tracer capability or capacity",
        )));
    }
    let capacity = Arc::new(cap);
    let mut wake = app.wake.subscribe();
    let stream = async_stream::stream! {
        yield Ok(Event::default().comment("connected"));
        let mut last = None;
        loop {
            // Subscribe before reading so a concurrent commit cannot be lost.
            let key = key.clone();
            let cap = Arc::clone(&capacity);
            match app.db(move |db| db.assignment(&key, ModelEffort {
                model: &cap.model, effort: &cap.effort,
            })).await {
                Ok(Some(a)) if last != Some(a.run_id) => {
                    last = Some(a.run_id);
                    yield Event::default().json_data(a).map_err(std::io::Error::other);
                }
                Ok(_) => (),
                Err(_) => {
                    yield Err(std::io::Error::other("assignment unavailable"));
                    break;
                }
            }
            if wake.changed().await.is_err() { break; }
        }
    };
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

async fn start(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<Start>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    app.db(move |db| db.start(id, &key, body)).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn launch(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
) -> Result<Json<Launch>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.launch(id, &key)).await?))
}
async fn log(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<LogChunk>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    app.db(move |db| db.log(id, &key, body)).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn finish(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<Finish>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&h)?;
    let receipt = app.db(move |db| db.finish(id, &key, body)).await?;
    app.wake.send_replace(());
    Ok(Json(receipt))
}

async fn holds(State(app): State<App>, h: HeaderMap) -> Result<Json<Vec<String>>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.holds(&key)).await?))
}

async fn ownership(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<OwnershipReport>,
) -> Result<Json<Directive>, ApiError> {
    let key = bearer(&h)?;
    let observation = body.observation;
    let reply = app.db(move |db| db.ownership(id, &key, body)).await?;
    if !matches!(observation, Ownership::Live) {
        app.wake.send_replace(());
    }
    Ok(Json(reply))
}

async fn external_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.external_workflow(id, &key)).await?,
    ))
}

async fn external_complete(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<Complete>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&h)?;
    let view = app
        .db(move |db| db.external_complete(id, &key, body))
        .await?;
    app.wake.send_replace(());
    Ok(Json(view))
}

async fn run_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.run_workflow(id, &key)).await?))
}

async fn run_complete(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<Complete>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&h)?;
    let view = app.db(move |db| db.run_complete(id, &key, body)).await?;
    Ok(Json(view))
}
