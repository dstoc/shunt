pub(crate) mod activity;
mod artifacts;
mod comments;
pub(crate) use comments::AgentCommentPage;
mod context;
mod deployment;
mod folders;
mod guidance;
mod health;
mod integration_grant;
mod integration_key;
pub(crate) mod issue_watch;
mod issues;
mod journals;
mod owner_activation;
mod owner_projects;
mod qualified_activity;
mod qualified_transition;
mod usage_export;

use shunt::workflow_graph::{MAX_DEFINITION_BYTES, MAX_WORKFLOW_EDIT_BYTES, WorkflowDefinition};
use std::future::IntoFuture;
use std::io::{Read, Write};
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
    routing::{get, post, put},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use shunt::protocol::*;
use shunt::runner_declaration::Declaration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use crate::store::agent_controls::ActiveAgentRun;
use crate::store::agent_work::{Act, Claim, Register};
use crate::store::agents::{ActionReceipt, Admission, INVALID_REPOSITORY_DECLARATION};
use crate::store::restore::RestoreStatus;
use crate::{
    api_key::Kind,
    auth::Keys,
    store::{Error, Store},
};

#[derive(clap::Args)]
pub struct Options {
    /// Standalone database file to open or create.
    #[arg(
        long,
        required_unless_present = "deployment",
        conflicts_with = "deployment"
    )]
    database: Option<PathBuf>,
    /// Local deployment directory containing a registry and instance databases.
    #[arg(long, conflicts_with_all = ["workflow_definition", "guidance"])]
    deployment: Option<PathBuf>,
    /// JSON workflow definition to install at startup.
    #[arg(long)]
    workflow_definition: Option<PathBuf>,
    /// Loopback address and port to listen on.
    #[arg(long, default_value = "127.0.0.1:3000")]
    listen: SocketAddr,
    /// Initial guidance text for agent launches.
    #[arg(long, default_value = "")]
    guidance: String,
}

pub async fn serve(o: Options) -> anyhow::Result<()> {
    ensure!(
        o.listen.ip().is_loopback(),
        "the tracer requires a loopback listen address"
    );
    ensure!(o.guidance.len() <= 8192, "invalid launch configuration");
    ensure!(
        std::env::var_os("SHUNT_EXTERNAL_KEY").is_none(),
        "SHUNT_EXTERNAL_KEY is no longer supported; register an integration key through the owner CLI"
    );
    let seed = crate::secret("SHUNT_SERVER_SEED")?;
    // Install handlers before opening SQLite or publishing the listening address.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (shutdown, stopped) = watch::channel(());
    let definition = if let Some(file) = o.workflow_definition {
        let mut bytes = Vec::new();
        std::fs::File::open(file)?
            .take(MAX_DEFINITION_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Some(WorkflowDefinition::parse_json(&bytes)?)
    } else {
        None
    };
    // Reserve the address before SQLite commits setup, imports or recovery.
    let listener = tokio::net::TcpListener::bind(o.listen)
        .await
        .context("bind Shunt server")?;
    let address = listener.local_addr()?;
    let mut apps = Vec::new();
    let http_routes = if let Some(directory) = o.deployment {
        let keys = Keys::deployment(&seed)?;
        let mut registry = crate::deployment::Registry::open(&directory, keys.fingerprint())?;
        registry.reconcile_runner_connections()?;
        let backoff_clock = registry.runner_backoff_clock()?;
        let instances = registry.instances()?;
        ensure!(
            !instances.is_empty(),
            "deployment has no registered instances"
        );
        let deployment = registry.deployment_id()?;
        let registry_path = registry.database_path();
        let mut http_routes = Router::new().route("/healthz", get(health::live));
        let mut instance_routes = std::collections::BTreeMap::new();
        for instance in instances {
            let keys = Keys::deployment(&seed)?;
            let boundary = crate::deployment::Boundary {
                registry: &registry_path,
                deployment,
                instance: &instance,
            };
            let mut store = Store::open_bound(&registry.instance_file(&instance), keys, boundary)?;
            store.set_deployment_backoff_clock(backoff_clock);
            let app = App::new(store, stopped.clone());
            let router = routes(app.clone());
            let scoped = router
                .clone()
                .layer(axum::middleware::from_fn(reject_local_runner_routes));
            http_routes = http_routes.nest(&format!("/instances/{}", instance.id), scoped);
            instance_routes.insert(instance.id, (app.clone(), router));
            apps.push(app);
        }
        http_routes.merge(deployment::routes(
            registry,
            keys,
            instance_routes,
            backoff_clock,
        ))
    } else {
        let user = crate::secret("SHUNT_USER_KEY")?;
        ensure!(
            Kind::of(&user) == Some(Kind::Owner),
            "SHUNT_USER_KEY must be a typed bearer with prefix {}",
            Kind::Owner.prefix()
        );
        let keys = Keys::server(&seed, &user)?;
        let path = o.database.context("standalone database path missing")?;
        let store = Store::open(&path, keys, o.guidance, definition.as_ref())?;
        let app = App::new(store, stopped.clone());
        let http_routes = routes(app.clone());
        apps.push(app);
        http_routes
    };
    println!("http://{address}");
    std::io::stdout().flush()?;
    let server = axum::serve(listener, http_routes)
        .with_graceful_shutdown(Stopped(stopped).wait())
        .into_future();
    tokio::pin!(server);
    // Own every scheduling and recovery task so none start work during drain.
    let mut workers: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> =
        Vec::new();
    for app in apps {
        workers.push(Box::pin(app.clone().schedule()));
        workers.push(Box::pin(async move { app.sweep().await }));
    }
    tokio::select! {
        biased;
        _ = terminate.recv() => (),
        _ = interrupt.recv() => (),
        result = &mut server => return Ok(result?),
        _ = futures_util::future::select_all(workers) => anyhow::bail!("scheduler or recovery timer exited unexpectedly"),
    }
    drop(shutdown);
    // An incomplete request or a client that never reads its response cannot
    // hold the server forever. On return, main drops the dedicated runtime,
    // which cancels remaining connections and joins started blocking jobs.
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .context("HTTP shutdown grace expired")??;
    Ok(())
}

async fn reject_local_runner_routes(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    // No instance may open its own runner registration or capacity view.
    // Those operations belong on the deployment registry.
    if path.starts_with("/v1/runner")
        || path.starts_with("/v1/member-keys")
        || path.starts_with("/v1/agent-launches")
        || path.starts_with("/v1/work-availability")
        || path.starts_with("/v1/runs/")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

fn routes(app: App) -> Router {
    Router::new()
        .route("/healthz", get(health::live))
        .route("/readyz", get(health::ready))
        .merge(context::routes())
        .route("/v1/prompts", get(guidance::prompts))
        .route(
            "/v1/prompts/{item}",
            get(guidance::prompt).put(guidance::edit),
        )
        .route(
            "/v1/projects/{project}/states/{state}/journal",
            get(journals::show)
                .post(journals::append)
                .put(journals::rewrite),
        )
        .route(
            "/v1/projects/{project}/states/{state}/journal/versions",
            get(journals::history),
        )
        .route("/v1/journals/{revision}/{state}", get(guidance::owner))
        .route(
            "/v1/projects/{project}/states/{state}/agent-pairs",
            get(agent_pairs)
                .put(set_agent_pairs)
                .layer(DefaultBodyLimit::max(17 * 1024)),
        )
        .route("/v1/restore", get(restore_status).post(activate_restore))
        .route("/v1/policy", get(read_policy).put(replace_policy))
        .route(
            "/v1/members",
            get(list_members)
                .post(grant_member)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route("/v1/members/{id}/revoke", post(revoke_member))
        .route(crate::member_enrollment::KEYS_PATH, get(list_member_keys))
        .route(
            crate::member_enrollment::KEY_PATH,
            post(add_member_key)
                .put(rotate_member_key)
                .delete(revoke_member_key)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/workflows",
            post(create_workflow).layer(DefaultBodyLimit::max(MAX_WORKFLOW_EDIT_BYTES)),
        )
        .route(
            "/v1/workflows/{id}",
            get(owner_workflow)
                .put(edit_workflow)
                .delete(retire_workflow)
                .layer(DefaultBodyLimit::max(MAX_WORKFLOW_EDIT_BYTES)),
        )
        .merge(owner_projects::routes())
        .merge(integration_grant::routes())
        .merge(integration_key::routes())
        .merge(owner_activation::routes())
        .route("/v1/issues", get(issues::list_configured).post(create))
        .route("/v1/issues/{id}", get(show).patch(issues::edit))
        .route("/v1/issues/{id}/move", post(issues::move_issue))
        .route(
            "/v1/projects/{project}/issues/{id}/move",
            post(issues::move_issue),
        )
        .route(
            "/v1/issues/{id}/runner-consent",
            get(issues::consent).put(issues::set_consent),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/runner-consent",
            get(issues::consent).put(issues::set_consent),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/labels",
            get(issues::labels)
                .patch(issues::change_label)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route("/v1/issues/{id}/park", post(issues::park))
        .route(
            "/v1/projects/{project}/issues/{id}/park",
            post(issues::park),
        )
        .route("/v1/issues/{id}/resume", post(issues::resume))
        .route(
            "/v1/projects/{project}/issues/{id}/resume",
            post(issues::resume),
        )
        .merge(usage_export::routes())
        .route(
            "/v1/issues/{id}/comments",
            get(comments::list)
                .post(comments::append)
                .layer(DefaultBodyLimit::max(comments::BODY_LIMIT)),
        )
        .route(
            "/v1/issues/{id}/comments/{comment}",
            axum::routing::patch(comments::edit).layer(DefaultBodyLimit::max(comments::BODY_LIMIT)),
        )
        .route(
            "/v1/issues/{id}/comments/{comment}/history",
            get(comments::history),
        )
        .route("/v1/issues/{id}/runs/{run}", get(show_run))
        .route(
            "/v1/projects/{project}/issues/{id}/runs/{run}",
            get(show_run),
        )
        .route(
            "/v1/issues/{id}/claims/{claim}/revoke",
            post(issues::revoke_claim),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/claims/{claim}/revoke",
            post(issues::revoke_claim),
        )
        .route(
            "/v1/issues/{id}/artifacts",
            get(artifacts::find_version)
                .post(artifacts::upload)
                .layer(DefaultBodyLimit::max(crate::artifacts::LIMIT)),
        )
        .route(
            "/v1/issues/{id}/artifacts/{version}",
            get(artifacts::download),
        )
        .route(
            "/v1/issues/{id}/artifacts/reaffirm",
            post(artifacts::reaffirm).layer(DefaultBodyLimit::max(2048)),
        )
        .route("/v1/issues/{id}/artifacts/names", get(artifacts::names))
        .route(
            "/v1/issues/{id}/artifacts/versions",
            get(artifacts::versions),
        )
        .route(
            "/v1/issues/{id}/folders",
            get(folders::current)
                .post(folders::upload)
                .layer(DefaultBodyLimit::max(crate::artifacts::folder::MAX_PAYLOAD)),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/folders",
            get(folders::current)
                .post(folders::upload)
                .layer(DefaultBodyLimit::max(crate::artifacts::folder::MAX_PAYLOAD)),
        )
        .route("/v1/issues/{id}/folders/{version}", get(folders::manifest))
        .route(
            "/v1/projects/{project}/issues/{id}/folders/{version}",
            get(folders::manifest),
        )
        .route(
            "/v1/projects/{project}/issues/{id}/folders/{version}/member",
            get(folders::member),
        )
        .route(
            "/v1/issues/{id}/folders/{version}/member",
            get(folders::member),
        )
        .route(
            "/v1/issues/{id}/blockers/{prerequisite}",
            put(set_blocker).delete(set_blocker),
        )
        .route("/v1/issues/{id}/duplicate", post(change_duplicate))
        .route(
            "/v1/projects/{project}/issues/{id}/duplicate",
            post(change_duplicate),
        )
        .route("/v1/issues/{id}/review", post(review_proposal))
        .route("/v1/agents/{id}/issues", post(propose_issue))
        .route("/v1/agents/{id}/issues/resolve", get(resolve_agent_issue))
        .route(
            "/v1/agents/{id}/executions/{execution}/issues/{issue}/artifacts",
            post(artifacts::upload_for_agent).layer(DefaultBodyLimit::max(crate::artifacts::LIMIT)),
        )
        .route(
            "/v1/agents/{id}/issues/{issue}/handoff",
            post(confirm_handoff),
        )
        .route(
            "/v1/agents/{id}/issues/{issue}/workflow",
            get(agent_issue_workflow),
        )
        .route(
            "/v1/agents/{id}/issues/{issue}/action",
            post(agent_issue_action),
        )
        .route("/v1/activity", get(activity::subscribe_actor))
        .merge(qualified_activity::routes())
        .merge(issue_watch::routes())
        .merge(qualified_transition::routes())
        .route("/v1/issues/{id}/activity", get(activity::subscribe))
        .route("/v1/issues/{id}/workflow", get(external_workflow))
        .route(
            "/v1/issues/{id}/workflow/{action}",
            post(owner_lifecycle_action),
        )
        .route(
            "/v1/integration/issues/{id}/transition/{action}",
            post(integration_transition),
        )
        .route(
            "/v1/agents/{id}/claims/{claim}/workflow",
            get(claim_workflow),
        )
        .route(
            "/v1/work-availability",
            post(work_availability).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/v1/agent-launches", post(register_agent))
        .route("/v1/agents", get(list_active_agents))
        .route("/v1/agents/{id}/queue", get(agent_queue))
        .route("/v1/agents/{id}/claims", post(agent_claim))
        .route("/v1/agents/{id}/claims/{claim}/action", post(agent_action))
        .route("/v1/agents/{id}", get(agent_history))
        .route(
            "/v1/agents/{id}/journal",
            get(guidance::agent_journal)
                .post(guidance::agent_append)
                .put(guidance::agent_rewrite),
        )
        .route("/v1/agents/{id}/cancel", post(cancel_agent))
        .route(
            "/v1/runner/declarations/{generation}",
            axum::routing::put(replace_declaration).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            crate::runner_registration::PATH,
            get(list_runners)
                .post(register_runner)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            crate::runner_registration::KEY_PATH,
            axum::routing::put(rotate_runner_key)
                .delete(revoke_runner_key)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route("/v1/runner/holds", get(holds))
        .route(crate::store::runner_activity::PATH, get(runner_activity))
        .route(
            crate::runner_pickup::PATH,
            get(runner_pickup)
                .put(set_runner_pickup)
                .layer(DefaultBodyLimit::max(256)),
        )
        .route("/v1/runs/{id}/ownership", post(ownership))
        .route("/v1/runs/{id}/start", post(start))
        .route("/v1/runs/{id}/launch", get(launch))
        .route("/v1/runs/{id}/logs", post(log))
        .route("/v1/runs/{id}/finish", post(finish))
        .layer(DefaultBodyLimit::max(512 * 1024))
        .with_state(app)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Ready,
    Failed,
}

#[derive(Clone)]
struct Stopped(watch::Receiver<()>);

impl Stopped {
    fn is_stopped(&self) -> bool {
        self.0.has_changed().is_err()
    }

    async fn wait(mut self) {
        let _ = self.0.changed().await;
    }
}

#[derive(Clone)]
struct App {
    store: Arc<Mutex<Store>>,
    repository_lookups: Arc<Semaphore>,
    stopped: Stopped,
    wake: watch::Sender<()>,
    delivery: watch::Sender<Delivery>,
}

#[derive(Default)]
struct DispatchScan {
    actor: crate::store::agent_work::ActorRouteScan,
    rescan: bool,
}

impl App {
    fn new(store: Store, stopped: watch::Receiver<()>) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            repository_lookups: Arc::new(Semaphore::new(4)),
            stopped: Stopped(stopped),
            wake: watch::channel(()).0,
            delivery: watch::channel(Delivery::Ready).0,
        }
    }

    async fn sweep(&self) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            match self.db(Store::tick).await {
                Ok(tick) => {
                    if tick.dispatch_changed {
                        self.wake.send_replace(());
                    }
                    if let Some(error) = tick.runner_activity_error {
                        eprintln!("runner activity disconnect retry failed: {error}");
                    }
                }
                Err(_) => eprintln!("recovery sweep failed; retrying"),
            }
        }
    }

    // A single worker coalesces schedule changes. Store guards are released
    // before evaluating the policy. A new wake during a scan triggers another pass.
    async fn schedule(self) {
        let mut wake = self.wake.subscribe();
        loop {
            if let Err(error) = self.dispatch_ready(&mut wake).await {
                if !matches!(error, ApiError::Busy) {
                    self.delivery.send_replace(Delivery::Failed);
                    eprintln!("dispatch failed; retrying");
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                continue;
            }
            if wake.changed().await.is_err() {
                break;
            }
        }
    }

    async fn dispatch_ready(&self, wake: &mut watch::Receiver<()>) -> Result<(), ApiError> {
        let mut scan = DispatchScan::default();
        while self.dispatch_round(&mut scan, wake).await? {}
        Ok(())
    }

    async fn dispatch_round(
        &self,
        scan: &mut DispatchScan,
        wake: &mut watch::Receiver<()>,
    ) -> Result<bool, ApiError> {
        let mut worked = false;
        for project in self.db(|db| Ok(db.dispatch_projects())).await? {
            if self.stopped.is_stopped() {
                return Ok(false);
            }
            let Some((work, project)) = self
                .db(move |db| Ok(db.next_destination(&project)?.map(|work| (work, project))))
                .await?
            else {
                continue;
            };
            self.evaluate_destination(project, work, false).await?;
            worked = true;
        }
        if self.stopped.is_stopped() {
            return Ok(false);
        }
        let mut actor = std::mem::take(&mut scan.actor);
        let (actor, turn) = self
            .db(move |db| {
                let turn = db.next_actor_destination(&mut actor)?;
                Ok((actor, turn))
            })
            .await?;
        scan.actor = actor;
        // Consume wakes between turns without rewinding unfinished pages.
        if wake.has_changed().unwrap_or(false) {
            wake.borrow_and_update();
            scan.rescan = true;
        }
        use crate::store::agent_work::ActorRouteTurn;
        match turn {
            ActorRouteTurn::Done if std::mem::take(&mut scan.rescan) => {
                scan.actor = Default::default();
                worked = true;
            }
            ActorRouteTurn::Done => (),
            ActorRouteTurn::Continue => worked = true,
            ActorRouteTurn::Evaluate(project, work) => {
                self.evaluate_destination(project, *work, false).await?;
                worked = true;
            }
        }
        // Coalesce progress once per round. A declared sibling gets a turn
        // even while the configured project keeps producing new work.
        self.delivery.send_replace(Delivery::Ready);
        Ok(worked)
    }

    async fn evaluate_destination(
        &self,
        project: String,
        work: crate::store::agent_routes::Evaluation,
        notify: bool,
    ) -> Result<(), ApiError> {
        let result = tokio::task::spawn_blocking(move || work.evaluate())
            .await
            .map_err(|_| ApiError::Internal)?
            .ok_or(ApiError::Busy)?;
        let stopped = self.stopped.clone();
        let notify = notify.then(|| (self.wake.clone(), self.delivery.clone()));
        self.db(move |db| {
            if stopped.is_stopped() {
                return Ok(());
            }
            db.publish_destination(&project, result)?;
            // Unlike the dispatch loop, a request may disappear after commit.
            if let Some((wake, delivery)) = notify {
                wake.send_replace(());
                delivery.send_replace(Delivery::Ready);
            }
            Ok(())
        })
        .await
    }

    async fn refresh_direct_issue_route(
        &self,
        project: &str,
        issue: &str,
        key: &str,
    ) -> Result<(), ApiError> {
        let (project, issue, key) = (project.to_owned(), issue.to_owned(), key.to_owned());
        if let Some((project, work)) = self
            .db(move |db| db.observe_direct_issue_route(&issue, &key, &project))
            .await?
        {
            self.evaluate_destination(project, work, true).await?;
        }
        Ok(())
    }

    // A request may disappear after SQLite commits. Wake from the same
    // blocking job so a lost response cannot strand ready work.
    async fn change<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, ApiError> {
        let wake = self.wake.clone();
        self.db(move |db| {
            let result = op(db)?;
            wake.send_replace(());
            Ok(result)
        })
        .await
    }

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
    Busy,
    Domain(Error),
    Internal,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, message) = match self {
            Self::Domain(Error::ArtifactGates(gates)) => {
                return (StatusCode::CONFLICT, Json(json!({
                    "artifact_gates": gates,
                    "next_step": "Attach or reaffirm matching evidence for unmet gates, inspect again, and supply the current versions in order."
                }))).into_response();
            }
            Self::Domain(e) => {
                let code = match e {
                    Error::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
                    Error::Missing | Error::MissingArtifact | Error::MissingWorkflow => {
                        StatusCode::NOT_FOUND
                    }
                    Error::Conflict(_)
                    | Error::WorkflowStateInUse { .. }
                    | Error::WorkflowInUse { .. }
                    | Error::ArtifactGates(_)
                    | Error::OfferProjectChanged => StatusCode::CONFLICT,
                    Error::Unauthorized => StatusCode::FORBIDDEN,
                    Error::CapabilityUnavailable | Error::OfferPairWithdrawn => {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                    Error::Database(_)
                    | Error::Json(_)
                    | Error::InvalidActivity
                    | Error::ClaimCursorUnavailable
                    | Error::InvalidFolderManifest => StatusCode::INTERNAL_SERVER_ERROR,
                };
                (code, e.to_string())
            }
            Self::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "policy evaluator busy".into(),
            ),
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
    project: Option<Path<String>>,
    h: HeaderMap,
    Json(req): Json<CreateIssue<String>>,
) -> Result<Json<Created>, ApiError> {
    let key = bearer(&h)?;
    let project = project.map(|Path(project)| project);
    let result = app
        .change(move |db| db.create(&key, project.as_deref(), req))
        .await?;
    Ok(Json(result))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockerActor {
    run_id: Option<Uuid>,
    execution_id: Option<Uuid>,
    dependent_project: Option<String>,
    prerequisite_project: Option<String>,
}

async fn set_blocker(
    State(app): State<App>,
    Path((issues::BareIssuePath(dependent), issues::BareIssuePath(prerequisite))): Path<(
        issues::BareIssuePath,
        issues::BareIssuePath,
    )>,
    method: axum::http::Method,
    headers: HeaderMap,
    actor: Result<Query<BlockerActor>, axum::extract::rejection::QueryRejection>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    let Query(actor) =
        actor.map_err(|_| ApiError::Domain(Error::Invalid("invalid blocker actor")))?;
    let add = method == axum::http::Method::PUT;
    let scope = issue_scope(actor.run_id, actor.execution_id)?;
    app.change(move |db| match scope {
        None => db.set_blocker_references(
            &key,
            (&dependent, actor.dependent_project.as_deref()),
            (&prerequisite, actor.prerequisite_project.as_deref()),
            add,
        ),
        Some(scope) => db.set_agent_blocker_references(
            scope,
            &key,
            (&dependent, actor.dependent_project.as_deref()),
            (&prerequisite, actor.prerequisite_project.as_deref()),
            add,
        ),
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct DuplicateIssuePath {
    project: Option<String>,
    id: String,
}

async fn change_duplicate(
    State(app): State<App>,
    Path(DuplicateIssuePath { project, id }): Path<DuplicateIssuePath>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
    Json(edit): Json<ChangeDuplicate<String>>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    app.change(move |db| match (project.as_deref(), actor) {
        (project, Some(scope)) => {
            db.change_agent_duplicate_references(&key, scope, project, &id, edit)
        }
        (project, None) => db.change_duplicate_references(&key, project, &id, edit),
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn propose_issue(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(req): Json<ProposeIssue>,
) -> Result<Json<Created>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.change(move |db| db.propose(id, &key, req)).await?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentIssueLookup {
    execution_id: Uuid,
    reference: String,
}

async fn resolve_agent_issue(
    State(app): State<App>,
    Path(run): Path<Uuid>,
    headers: HeaderMap,
    Query(lookup): Query<AgentIssueLookup>,
) -> Result<Json<Uuid>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            db.resolve_issue_for_agent(&key, (run, lookup.execution_id), &lookup.reference)
        })
        .await?,
    ))
}

async fn confirm_handoff(
    State(app): State<App>,
    Path((id, issues::BareIssuePath(issue))): Path<(Uuid, issues::BareIssuePath)>,
    h: HeaderMap,
    Query(query): Query<AgentIssueProjectQuery>,
    Json(req): Json<ConfirmHandoff>,
) -> Result<Json<AgentHandoff>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.change(move |db| {
            db.confirm_handoff_reference(id, &key, (&issue, query.project.as_deref()), req)
        })
        .await?,
    ))
}

async fn review_proposal(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(req): Json<Review>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    app.change(move |db| db.review(&key, id, req)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct IssueActor {
    run_id: Option<Uuid>,
    execution_id: Option<Uuid>,
}

fn issue_actor(
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Option<(Uuid, Uuid)>, ApiError> {
    let Query(actor) =
        actor.map_err(|_| ApiError::Domain(Error::Invalid("invalid issue actor")))?;
    issue_scope(actor.run_id, actor.execution_id)
}

fn issue_scope(
    run_id: Option<Uuid>,
    execution_id: Option<Uuid>,
) -> Result<Option<(Uuid, Uuid)>, ApiError> {
    match (run_id, execution_id) {
        (None, None) => Ok(None),
        (Some(run), Some(execution)) => Ok(Some((run, execution))),
        _ => Err(ApiError::Domain(Error::Invalid(
            "provide run_id and execution_id together",
        ))),
    }
}

async fn show(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    actor: Result<Query<IssueActor>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&h)?;
    let actor = issue_actor(actor)?;
    Ok(match actor {
        Some(scope) => {
            Json(app.db(move |db| db.show_for_agent(&key, scope, id)).await?).into_response()
        }
        None => Json(app.db(move |db| db.show(&key, id)).await?).into_response(),
    })
}

#[derive(serde::Deserialize)]
#[serde(try_from = "IssueRunParams")]
struct IssueRun {
    project: Option<String>,
    id: String,
    run: Uuid,
}

#[derive(serde::Deserialize)]
struct IssueRunParams {
    project: Option<String>,
    id: String,
    run: Uuid,
}

impl TryFrom<IssueRunParams> for IssueRun {
    type Error = &'static str;

    fn try_from(path: IssueRunParams) -> Result<Self, Self::Error> {
        issues::require_legacy_issue_uuid(path.project.as_deref(), &path.id)?;
        Ok(Self {
            project: path.project,
            id: path.id,
            run: path.run,
        })
    }
}

async fn show_run(
    State(app): State<App>,
    Path(path): Path<IssueRun>,
    h: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    // Retain the existing JSON object ordering on the wire.
    Ok(Json(
        app.db(move |db| {
            Ok(serde_json::to_value(db.show_run(
                &key,
                path.project.as_deref(),
                path.id.as_str(),
                path.run,
            )?)?)
        })
        .await?,
    ))
}

async fn agent_pairs(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<crate::store::agent_settings::Setting>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.agent_setting(&key, &project, state))
            .await?,
    ))
}

async fn set_agent_pairs(
    State(app): State<App>,
    Path((project, state)): Path<(String, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<crate::store::agent_settings::SetPairs>,
) -> Result<Json<crate::store::agent_settings::Setting>, ApiError> {
    let key = bearer(&headers)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (setting, changed) = db.set_agent_pairs(&key, &project, state, body)?;
            if changed {
                wake.send_replace(());
            }
            Ok(setting)
        })
        .await?,
    ))
}

async fn project_pickup(
    State(app): State<App>,
    Path(project): Path<String>,
    h: HeaderMap,
) -> Result<Json<crate::project_pause::ProjectView>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.project_pickup(&key, Some(&project)))
            .await?,
    ))
}

async fn set_project_pickup(
    State(app): State<App>,
    Path(project): Path<String>,
    h: HeaderMap,
    Json(body): Json<crate::project_pause::SetPickup>,
) -> Result<Json<crate::project_pause::ProjectView>, ApiError> {
    let key = bearer(&h)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (control, changed) = db.set_project_pickup(&key, Some(&project), body)?;
            if changed && control.agent_pickup_supported {
                wake.send_replace(());
            }
            Ok(control)
        })
        .await?,
    ))
}

async fn set_project_archived(
    State(app): State<App>,
    Path(project): Path<String>,
    h: HeaderMap,
    Json(body): Json<crate::project_pause::SetArchive>,
) -> Result<Json<crate::project_pause::ProjectView>, ApiError> {
    let key = bearer(&h)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (control, changed) =
                db.set_project_archived(&key, Some(&project), body.base_revision, body.archived)?;
            if changed {
                wake.send_replace(());
            }
            Ok(control)
        })
        .await?,
    ))
}

async fn set_project_default_workflow(
    State(app): State<App>,
    Path(project): Path<String>,
    h: HeaderMap,
    Json(body): Json<crate::project_pause::SetDefaultWorkflow>,
) -> Result<Json<crate::project_pause::ProjectView>, ApiError> {
    let key = bearer(&h)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (control, changed) = db.set_project_default_workflow(&key, Some(&project), body)?;
            if changed && control.agent_pickup_supported {
                wake.send_replace(());
            }
            Ok(control)
        })
        .await?,
    ))
}

async fn restore_status(
    State(app): State<App>,
    h: HeaderMap,
) -> Result<Json<RestoreStatus>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.restore_status(&key)).await?))
}

#[derive(serde::Deserialize)]
struct ActivateRestore {
    restore_id: Uuid,
    original_fenced: bool,
}
async fn activate_restore(
    State(app): State<App>,
    h: HeaderMap,
    Json(req): Json<ActivateRestore>,
) -> Result<Json<RestoreStatus>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.change(move |db| db.activate_restored(&key, req.restore_id, req.original_fenced))
            .await?,
    ))
}

async fn read_policy(State(app): State<App>, h: HeaderMap) -> Result<Json<Policy>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.destination_policy(&key)).await?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowRevision {
    revision: Option<u32>,
}

async fn owner_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(query): Query<WorkflowRevision>,
    h: HeaderMap,
) -> Result<Json<WorkflowDefinition>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.owner_workflow(&key, id, query.revision))
            .await?,
    ))
}

async fn create_workflow(
    State(app): State<App>,
    h: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<WorkflowDefinition>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.change(move |db| db.create_workflow(&key, &bytes))
            .await?,
    ))
}

async fn edit_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Json<WorkflowDefinition>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.change(move |db| db.edit_workflow(&key, id, &bytes))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
struct WorkflowRetirement {
    base_revision: u32,
}

async fn retire_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(query): Query<WorkflowRetirement>,
    h: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    app.change(move |db| db.retire_workflow(&key, id, query.base_revision))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn replace_policy(
    State(app): State<App>,
    h: HeaderMap,
    Json(req): Json<ReplacePolicy>,
) -> Result<Json<Policy>, ApiError> {
    let key = bearer(&h)?;
    let auth = key.clone();
    let revision = app
        .db(move |db| Ok(db.destination_policy(&auth)?.revision))
        .await?;
    if req.base_revision != revision {
        return Err(ApiError::Domain(Error::Conflict("stale policy revision")));
    }
    if req.source.len() > shunt_policy::SOURCE_MAX {
        return Err(ApiError::Domain(Error::Invalid(
            "routing source exceeds 16 KiB",
        )));
    }
    let req = tokio::task::spawn_blocking(move || {
        if !req.source.is_empty() {
            shunt_policy::validate_destination(&req.source)
                .map_err(|_| ApiError::Domain(Error::Invalid("invalid destination program")))?;
        }
        Ok::<_, ApiError>(req)
    })
    .await
    .map_err(|_| ApiError::Internal)??;
    let installed = app
        .change(move |db| db.install_destination(&key, req))
        .await?;
    Ok(Json(installed))
}

// Only the active generation can take the runner offline when its stream closes.
struct RunnerStream(App, Uuid, Uuid);
impl Drop for RunnerStream {
    fn drop(&mut self) {
        if let Ok(mut db) = self.0.store.lock() {
            match db.close_runner_stream(self.2, self.1) {
                Ok(false) => (),
                Ok(true) => {
                    self.0.wake.send_replace(());
                }
                Err(error) => {
                    eprintln!("could not record runner disconnect: {error}");
                    self.0.wake.send_replace(());
                }
            }
        }
    }
}

async fn replace_declaration(
    State(app): State<App>,
    Path(generation): Path<Uuid>,
    h: HeaderMap,
    Json(d): Json<Declaration>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    let delivery = app.delivery.clone();
    app.change(move |db| {
        db.declare_runner(&key, Some(generation), d)?;
        delivery.send_replace(Delivery::Ready);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_members(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::store::execution_access::Member>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(app.db(move |db| db.list_members(&key)).await?))
}

async fn grant_member(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<crate::member_enrollment::Grant>,
) -> Result<Json<crate::store::execution_access::Member>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.grant_member(&key, body.id, &body.fingerprint))
            .await?,
    ))
}

async fn revoke_member(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<crate::store::execution_access::Member>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.revoke_member(&key, id)).await?,
    ))
}

async fn list_member_keys(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::member_enrollment::KeyView>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(app.db(move |db| db.member_keys(&key)).await?))
}

async fn add_member_key(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<crate::member_enrollment::Fingerprint>,
) -> Result<Json<crate::member_enrollment::KeyView>, ApiError> {
    let key = bearer(&headers)?;
    let name = crate::member_enrollment::KeyName::new(name)
        .map_err(|e| ApiError::Domain(Error::Invalid(e)))?;
    Ok(Json(
        app.db(move |db| {
            db.change_member_key(
                &key,
                name,
                crate::store::member_keys::Mutation::Add(&body.fingerprint),
            )
        })
        .await?,
    ))
}

async fn rotate_member_key(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<crate::member_enrollment::Rotate>,
) -> Result<Json<crate::member_enrollment::KeyView>, ApiError> {
    let key = bearer(&headers)?;
    let name = crate::member_enrollment::KeyName::new(name)
        .map_err(|e| ApiError::Domain(Error::Invalid(e)))?;
    Ok(Json(
        app.change(move |db| {
            db.change_member_key(
                &key,
                name,
                crate::store::member_keys::Mutation::Rotate {
                    generation: body.generation,
                    proof: &body.fingerprint,
                },
            )
        })
        .await?,
    ))
}

async fn revoke_member_key(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<crate::member_enrollment::Revoke>,
) -> Result<Json<crate::member_enrollment::KeyView>, ApiError> {
    let key = bearer(&headers)?;
    let name = crate::member_enrollment::KeyName::new(name)
        .map_err(|e| ApiError::Domain(Error::Invalid(e)))?;
    Ok(Json(
        app.change(move |db| {
            db.change_member_key(
                &key,
                name,
                crate::store::member_keys::Mutation::Revoke {
                    generation: body.generation,
                },
            )
        })
        .await?,
    ))
}

async fn list_runners(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::store::runner_registry::RunnerInfo>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(app.db(move |db| db.list_runners(&key)).await?))
}

async fn register_runner(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_registration::Register>,
) -> Result<Json<crate::runner_registration::Registered>, ApiError> {
    let key = bearer(&headers)?;
    let result = app.db(move |db| db.register_runner(&key, body)).await?;
    Ok(Json(result))
}

async fn rotate_runner_key(
    State(app): State<App>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_registration::RotateKey>,
) -> Result<Json<crate::runner_registration::KeyStatus>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.change_runner_key(&key, runner, body.generation, Some(&body.bearer))
        })
        .await?,
    ))
}

async fn revoke_runner_key(
    State(app): State<App>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_registration::RevokeKey>,
) -> Result<Json<crate::runner_registration::KeyStatus>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.change_runner_key(&key, runner, body.generation, None))
            .await?,
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerActivityQuery {
    after: Option<String>,
}

async fn runner_activity(
    State(app): State<App>,
    Query(query): Query<RunnerActivityQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let page = app
        .db(move |db| db.runner_activity(&key, query.after.as_deref()))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}

async fn runner_pickup(
    State(app): State<App>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<crate::runner_pickup::PickupStatus>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.runner_pickup(&key, runner)).await?,
    ))
}

async fn set_runner_pickup(
    State(app): State<App>,
    Path(runner): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<crate::runner_pickup::SetPickup>,
) -> Result<Json<crate::runner_pickup::Pickup>, ApiError> {
    let key = bearer(&headers)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (setting, changed) = db.set_runner_pickup(&key, runner, body)?;
            if changed {
                wake.send_replace(());
            }
            Ok(setting)
        })
        .await?,
    ))
}

async fn work_availability(
    State(app): State<App>,
    h: HeaderMap,
    Json(d): Json<Declaration>,
) -> Result<Response, ApiError> {
    let key = bearer(&h)?;
    let owner = app.clone();
    let mut delivery = app.delivery.subscribe();
    let session = app
        .change(move |db| {
            let (runner, generation) = db.declare_runner(&key, None, d)?;
            owner.delivery.send_replace(Delivery::Ready);
            Ok(RunnerStream(owner, generation, runner))
        })
        .await?;
    let generation = session.1;
    let runner = session.2;
    let stopped = app.stopped.clone();
    let stream = async_stream::stream! {
        let _session = session;
        yield Ok(Event::default().comment("connected"));
        loop {
            match app.db(move |db| {
                if !db.active_runner_generation(runner, generation) { return Ok((false,None)); }
                Ok((true, db.availability_for(runner, generation)?))
            }).await {
                Ok((false, _)) => {
                    yield Ok(Event::default().comment("superseded"));
                    break;
                }
                Ok((true, Some(ready))) => {
                    yield Event::default().json_data(ready).map_err(std::io::Error::other);
                }
                Ok((true, None)) => (),
                Err(_) => { yield Err(std::io::Error::other("availability unavailable")); break; }
            }
            if delivery.changed().await.is_err() { break; }
            if *delivery.borrow_and_update() == Delivery::Failed {
                yield Err(std::io::Error::other("availability unavailable"));
                break;
            }
        }
    };
    let mut response = Sse::new(stream.take_until(stopped.wait()))
        .keep_alive(KeepAlive::default())
        .into_response();
    response.headers_mut().insert(
        "shunt-runner-generation",
        generation.to_string().parse().unwrap(),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

async fn register_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Register>,
) -> Result<Json<Assignment>, ApiError> {
    let key = bearer(&headers)?;
    let stopped = app.stopped.clone();
    let delivery = app.delivery.clone();
    Ok(Json(
        app.change(move |db| {
            if stopped.is_stopped() {
                return Err(Error::Conflict("server is stopping"));
            }
            let result = db.register_available(&key, body);
            if matches!(
                result,
                Err(Error::OfferProjectChanged
                    | Error::OfferPairWithdrawn
                    | Error::Conflict(INVALID_REPOSITORY_DECLARATION))
            ) {
                // The runner may have buffered the previous offer while its
                // slot was busy. Republish the current choice.
                delivery.send_replace(Delivery::Ready);
            }
            result
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
struct AgentExecution {
    execution_id: Uuid,
}

async fn agent_queue(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(execution): Query<AgentExecution>,
) -> Result<Json<Vec<crate::store::agent_work::Candidate>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| db.agent_candidates(&key, id, execution.execution_id))
            .await?,
    ))
}

async fn agent_claim(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Claim>,
) -> Result<Json<Uuid>, ApiError> {
    let key = bearer(&headers)?;
    let stopped = app.stopped.clone();
    Ok(Json(
        app.change(move |db| {
            if stopped.is_stopped() {
                return Err(Error::Conflict("server is stopping"));
            }
            db.take_published_claim(&key, id, body)
        })
        .await?,
    ))
}

async fn agent_action(
    State(app): State<App>,
    Path((id, claim)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<Act>,
) -> Result<Json<ActionReceipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.claim_action(id, &key, body.execution_id, claim, &body.action, body.body)
        })
        .await?,
    ))
}

#[derive(serde::Deserialize)]
struct AgentIssueWorkflowQuery {
    execution_id: Uuid,
    project: Option<String>,
}

#[derive(serde::Deserialize)]
struct AgentIssueProjectQuery {
    project: Option<String>,
}

async fn agent_issue_workflow(
    State(app): State<App>,
    Path((run, issues::BareIssuePath(issue))): Path<(Uuid, issues::BareIssuePath)>,
    headers: HeaderMap,
    Query(query): Query<AgentIssueWorkflowQuery>,
) -> Result<Json<ClaimWorkflow>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            db.issue_claim_workflow_reference(
                run,
                &key,
                query.execution_id,
                (&issue, query.project.as_deref()),
            )
        })
        .await?,
    ))
}

async fn agent_issue_action(
    State(app): State<App>,
    Path((run, issues::BareIssuePath(issue))): Path<(Uuid, issues::BareIssuePath)>,
    headers: HeaderMap,
    Query(query): Query<AgentIssueProjectQuery>,
    Json(body): Json<Act>,
) -> Result<Json<ActionReceipt>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| {
            db.issue_claim_action_reference(
                run,
                &key,
                body.execution_id,
                (&issue, query.project.as_deref()),
                &body.action,
                body.body,
            )
        })
        .await?,
    ))
}

async fn list_active_agents(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<ActiveAgentRun>>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(app.db(move |db| db.list_active_agents(&key)).await?))
}

async fn cancel_agent(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&headers)?;
    app.change(move |db| db.cancel_agent(&key, id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn agent_history(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&headers)?;
    // Retain the existing JSON object ordering on the wire.
    Ok(Json(
        app.db(move |db| Ok(serde_json::to_value(db.agent_history(&key, id)?)?))
            .await?,
    ))
}

async fn start(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<Start>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    let plan_key = key.clone();
    let admission = app
        .db(move |db| db.plan_registered_admission(id, &plan_key, body.execution_id))
        .await?;
    if let Admission::Pending(plan) = admission {
        let (plan, repository) = if plan.needs_lookup() {
            match app.repository_lookups.clone().try_acquire_owned() {
                Ok(permit) => tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let repository = plan.resolve_repositories();
                    (plan, repository)
                })
                .await
                .map_err(|_| ApiError::Internal)?,
                Err(_) => (plan, Err(Error::CapabilityUnavailable)),
            }
        } else {
            (plan, Ok(Vec::new()))
        };
        app.db(move |db| db.finish_registered_admission(*plan, &key, repository))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn launch(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Query(execution): Query<AgentExecution>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| Ok(json!(db.agent_inputs(id, &key, execution.execution_id)?)))
            .await?,
    ))
}
async fn log(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<ExecutionReport<LogChunk>>,
) -> Result<StatusCode, ApiError> {
    let key = bearer(&h)?;
    app.db(move |db| db.agent_log(id, &key, body.execution_id, body.report))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn finish(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
    Json(body): Json<ExecutionReport<Finish>>,
) -> Result<Json<Receipt>, ApiError> {
    let key = bearer(&h)?;
    let wake = app.wake.clone();
    let receipt = app
        .db(move |db| {
            let settlement = db.finish(id, &key, body.execution_id, body.report)?;
            if settlement.recorded {
                wake.send_replace(());
            }
            Ok(settlement.receipt)
        })
        .await?;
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
    let wake = app.wake.clone();
    let directive = app
        .db(move |db| {
            let (directive, changed) = db.ownership(id, &key, body)?;
            if changed {
                wake.send_replace(());
            }
            Ok(directive)
        })
        .await?;
    Ok(Json(directive))
}

async fn external_workflow(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    h: HeaderMap,
) -> Result<Json<ExternalWorkflow>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.actor_workflow(id, &key)).await?))
}

async fn owner_lifecycle_action(
    State(app): State<App>,
    Path((id, action)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(body): Json<LifecycleAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.lifecycle_action(id, &key, &action, body))
            .await?,
    ))
}

async fn integration_transition(
    State(app): State<App>,
    Path((id, action)): Path<(Uuid, String)>,
    headers: HeaderMap,
    Json(body): Json<shunt::protocol::TakeClaimAction>,
) -> Result<Json<WorkflowView>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.actor_action(id, &key, &action, body))
            .await?,
    ))
}

async fn claim_workflow(
    State(app): State<App>,
    Path((id, claim)): Path<(Uuid, Uuid)>,
    h: HeaderMap,
    Query(execution): Query<AgentExecution>,
) -> Result<Json<ClaimWorkflow>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.claim_workflow(id, &key, execution.execution_id, claim))
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shunt::workflow::{WORKFLOW_REVISION, WorkflowStateId};

    #[tokio::test]
    async fn routing_round_evaluates_granted_sibling_without_runner() -> anyhow::Result<()> {
        const OWNER: &str = "test-user";
        let root = tempfile::tempdir()?;
        let db = root.path().join("shunt.sqlite");
        let mut store = Store::open(
            &db,
            crate::auth::Keys::new(&"ab".repeat(32), OWNER, "test-runner", Some("sk-she-test"))?,
            String::new(),
            None,
        )?;
        let workflow = Uuid::parse_str(&store.project_pickup(OWNER, None)?.default_workflow_id)?;
        use crate::store::external_project_grants::GrantRequest;
        let grant = store
            .fixture_set_external_project_grant(OWNER, 0, GrantRequest::All)?
            .unwrap();
        store.owner_create_project(
            OWNER,
            crate::project_pause::CreateProject {
                id: "ops".into(),
                name: "Operations".into(),
                workflow_id: workflow,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        store.create_in_project(
            "ops",
            CreateIssue {
                workflow_id: None,
                title: "new sibling".into(),
                description: None,
                request_id: Uuid::new_v4(),

                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        store.install_destination(
            OWNER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        let (_shutdown, stopped) = watch::channel(());
        let (delivery, _) = watch::channel(Delivery::Ready);
        let (wake, _) = watch::channel(());
        let app = App {
            store: Arc::new(Mutex::new(store)),
            repository_lookups: Arc::new(Semaphore::new(1)),
            stopped: Stopped(stopped),
            wake,
            delivery,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            app.dispatch_ready(&mut app.wake.subscribe()),
        )
        .await?
        .map_err(|_| anyhow::anyhow!("dispatch rejected the grant"))?;
        assert_eq!(app.store.lock().unwrap().dispatch_projects(), ["default"]);
        drop(app);
        let route: (String, String, String) = rusqlite::Connection::open(db)?.query_row(
            "SELECT project_id,route_actor,grant_id FROM actor_route_projection",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(
            route,
            ("ops".into(), "tracer".into(), grant.grant_id.to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn wake_rescans_exhausted_actor_project_while_runner_work_continues() -> anyhow::Result<()>
    {
        const OWNER: &str = "test-user";
        let mut store = Store::open(
            std::path::Path::new(":memory:"),
            crate::auth::Keys::new(&"ab".repeat(32), OWNER, "test-runner", Some("sk-she-test"))?,
            String::new(),
            None,
        )?;
        let workflow = Uuid::parse_str(&store.project_pickup(OWNER, None)?.default_workflow_id)?;
        store.owner_create_project(
            OWNER,
            crate::project_pause::CreateProject {
                id: "ops".into(),
                name: "Operations".into(),
                workflow_id: workflow,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        use crate::store::external_project_grants::GrantRequest;
        store.fixture_set_external_project_grant(
            OWNER,
            0,
            GrantRequest::Selected(&["ops".into()]),
        )?;
        let issue = || CreateIssue {
            workflow_id: None,
            title: "routing fixture".into(),
            description: None,
            request_id: Uuid::new_v4(),

            blocked_by: Default::default(),
            blocks: Default::default(),
            duplicate_of: None,
        };
        for _ in 0..8 {
            store.create_in_project("default", issue())?;
        }
        store.install_destination(
            OWNER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent"} if input.project.id == "default"
destination := {"kind":"external_actor","actor":"tracer"} if input.project.id == "ops"
"#
                .into(),
            },
        )?;
        let (_shutdown, stopped) = watch::channel(());
        let (delivery, _) = watch::channel(Delivery::Ready);
        let (wake, mut changes) = watch::channel(());
        let app = App {
            store: Arc::new(Mutex::new(store)),
            repository_lookups: Arc::new(Semaphore::new(1)),
            stopped: Stopped(stopped),
            wake,
            delivery,
        };
        let mut scan = DispatchScan::default();
        assert!(
            app.dispatch_round(&mut scan, &mut changes)
                .await
                .ok()
                .unwrap()
        );

        // The first round exhausted the empty sibling. Every following
        // round still has unrelated default work and the same grant UUID.
        let new_issue = issue();
        assert!(
            app.change(move |db| db.create_in_project("ops", new_issue))
                .await
                .is_ok()
        );
        app.wake.send_replace(());
        assert!(changes.has_changed()?);
        assert!(
            app.dispatch_round(&mut scan, &mut changes)
                .await
                .ok()
                .unwrap()
        );
        assert!(app.store.lock().unwrap().next_destination("ops")?.is_some());
        assert!(
            app.dispatch_round(&mut scan, &mut changes)
                .await
                .ok()
                .unwrap()
        );
        let mut store = app.store.lock().unwrap();
        assert!(store.next_destination("default")?.is_some());
        assert!(
            store.next_destination("ops")?.is_none(),
            "wake did not restart the exhausted actor scan"
        );
        Ok(())
    }

    #[tokio::test]
    async fn routing_round_publishes_sibling_readiness_before_default_backlog_drains() {
        const OWNER: &str = "test-user";
        const RUNNER: &str = "test-runner";
        let mut store = Store::open(
            std::path::Path::new(":memory:"),
            crate::auth::Keys::new(&"ab".repeat(32), OWNER, RUNNER, None).unwrap(),
            String::new(),
            None,
        )
        .unwrap();
        let workflow = Uuid::parse_str(
            &store
                .project_pickup(OWNER, None)
                .unwrap()
                .default_workflow_id,
        )
        .unwrap();
        store
            .owner_create_project(
                OWNER,
                crate::project_pause::CreateProject {
                    id: "ops".into(),
                    name: "Ops".into(),
                    workflow_id: workflow,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )
            .unwrap();
        for (project, task) in [
            ("default", "first"),
            ("default", "second"),
            ("ops", "sibling"),
        ] {
            store
                .create_in_project(
                    project,
                    CreateIssue {
                        workflow_id: None,
                        title: task.into(),
                        description: None,
                        request_id: Uuid::new_v4(),

                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        duplicate_of: None,
                    },
                )
                .unwrap();
        }
        use shunt::context::{ContextPayload, ContextScope, RepositorySpec};
        store
            .owner_context_put(
                OWNER,
                Some("ops"),
                crate::store::context::UpsertContextItem {
                    item_id: Uuid::new_v4(),
                    base_revision: 0,
                    position: 0,
                    name: "ops".into(),
                    scope: ContextScope::Project {
                        project_id: "ops".into(),
                    },
                    payload: ContextPayload::Repository(RepositorySpec {
                        source: "/synthetic-scan-repository".into(),
                        reference: Some("main".into()),
                        checkout_dir: "ops".into(),
                    }),
                },
            )
            .unwrap();
        store
            .install_destination(
                OWNER,
                ReplacePolicy {
                    base_revision: 1,
                    source: r#"package shunt.routing
destination := {"kind":"agent"}
"#
                    .into(),
                },
            )
            .unwrap();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let generation = store
            .declare(
                RUNNER,
                None,
                Declaration::local_command().with_enabled_agents(Some(vec![
                    format!("ops/{workflow}/{state}").parse().unwrap(),
                ])),
            )
            .unwrap();
        assert!(store.availability(generation).unwrap().is_none());
        let (_shutdown, stopped) = watch::channel(());
        let (delivery, ready) = watch::channel(Delivery::Ready);
        let (wake, mut notified) = watch::channel(());
        let app = App {
            store: Arc::new(Mutex::new(store)),
            repository_lookups: Arc::new(Semaphore::new(1)),
            stopped: Stopped(stopped),
            wake,
            delivery,
        };
        assert!(
            app.dispatch_round(&mut Default::default(), &mut app.wake.subscribe())
                .await
                .ok()
                .unwrap()
        );
        assert!(ready.has_changed().unwrap());
        {
            let mut store = app.store.lock().unwrap();
            assert!(store.next_destination("default").unwrap().is_some());
            assert!(store.next_destination("ops").unwrap().is_none());
            assert!(store.availability(generation).unwrap().is_none());
        }
        let update = |key: &str, revision| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {key}").parse().unwrap(),
            );
            set_agent_pairs(
                State(app.clone()),
                Path(("ops".into(), Uuid::parse_str(state).unwrap())),
                headers,
                Json(crate::store::agent_settings::SetPairs {
                    base_revision: revision,
                    pairs: vec![crate::store::agent_settings::Pair {
                        model: FIXED_CHOICE.model.into(),
                        effort: FIXED_CHOICE.effort.into(),
                    }],
                }),
            )
        };
        assert!(matches!(
            update(RUNNER, 0).await,
            Err(ApiError::Domain(Error::Unauthorized))
        ));
        assert!(!notified.has_changed().unwrap());
        assert!(update(OWNER, 0).await.is_ok());
        assert!(notified.has_changed().unwrap());
        notified.borrow_and_update();
        assert!(matches!(
            update(OWNER, 0).await,
            Err(ApiError::Domain(Error::Conflict(_)))
        ));
        assert!(update(OWNER, 1).await.is_ok());
        assert!(!notified.has_changed().unwrap());
        assert_eq!(
            app.store
                .lock()
                .unwrap()
                .availability(generation)
                .unwrap()
                .unwrap()
                .project_id,
            "ops"
        );

        // Drive the real SSE body without a background scheduler so only the
        // withdrawn registration can emit the final replacement frame.
        app.dispatch_ready(&mut app.wake.subscribe())
            .await
            .ok()
            .unwrap();
        let mut runner = HeaderMap::new();
        runner.insert(
            header::AUTHORIZATION,
            format!("Bearer {RUNNER}").parse().unwrap(),
        );
        let response = work_availability(
            State(app.clone()),
            runner.clone(),
            Json(
                Declaration::local_command().with_enabled_agents(Some(
                    ["default", "ops"]
                        .map(|project| format!("{project}/{workflow}/{state}").parse().unwrap())
                        .into(),
                )),
            ),
        )
        .await
        .ok()
        .unwrap();
        let mut frames = response.into_body().into_data_stream();
        assert!(
            frames
                .next()
                .await
                .unwrap()
                .unwrap()
                .starts_with(b": connected")
        );
        async fn offer(
            frames: &mut axum::body::BodyDataStream,
        ) -> crate::store::agent_work::Availability {
            let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), frames.next())
                .await
                .expect("availability frame deadline")
                .unwrap()
                .unwrap();
            let data = std::str::from_utf8(&bytes)
                .unwrap()
                .strip_prefix("data: ")
                .unwrap();
            serde_json::from_str(data).unwrap()
        }
        let stale = offer(&mut frames).await;
        assert_eq!(stale.project_id, "default");
        assert_eq!(offer(&mut frames).await.project_id, "default");

        let mut owner = HeaderMap::new();
        owner.insert(
            header::AUTHORIZATION,
            format!("Bearer {OWNER}").parse().unwrap(),
        );
        assert!(
            set_agent_pairs(
                State(app.clone()),
                Path(("default".into(), Uuid::parse_str(state).unwrap())),
                owner,
                Json(crate::store::agent_settings::SetPairs {
                    base_revision: 1,
                    pairs: vec![]
                }),
            )
            .await
            .is_ok()
        );
        app.dispatch_ready(&mut app.wake.subscribe())
            .await
            .ok()
            .unwrap();
        let replacement = offer(&mut frames).await;
        assert_eq!(replacement.project_id, "ops");

        let mut delivery = app.delivery.subscribe();
        let mut wrong_generation = stale.clone();
        wrong_generation.generation = Uuid::new_v4();
        assert!(matches!(
            register_agent(
                State(app.clone()),
                runner.clone(),
                Json(Register {
                    request: Uuid::new_v4(),
                    available: wrong_generation,
                })
            )
            .await,
            Err(ApiError::Domain(Error::CapabilityUnavailable))
        ));
        assert!(!delivery.has_changed().unwrap());
        assert!(matches!(
            register_agent(
                State(app.clone()),
                runner.clone(),
                Json(Register {
                    request: Uuid::new_v4(),
                    available: stale,
                })
            )
            .await,
            Err(ApiError::Domain(Error::OfferPairWithdrawn))
        ));
        assert!(delivery.has_changed().unwrap());
        delivery.borrow_and_update();
        let repeated = offer(&mut frames).await;
        assert_eq!(repeated.project_id, replacement.project_id);
        assert_eq!(repeated.workflow, replacement.workflow);
        assert_eq!(repeated.state, replacement.state);
        assert!(
            register_agent(
                State(app),
                runner,
                Json(Register {
                    request: Uuid::new_v4(),
                    available: repeated,
                })
            )
            .await
            .is_ok()
        );
    }
}
