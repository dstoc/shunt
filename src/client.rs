use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TrySendError, sync_channel};
use std::time::{Duration, Instant};
use uuid::Uuid;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode, Url,
    blocking::{Client, RequestBuilder, Response},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use shunt::protocol::*;
use shunt::runner_declaration::{Declaration, Group, Pair, PickupScope};

use crate::executor::{
    CommandConfig, ExecutorConfig, ExecutorInput, USAGE_PARENT, WORKSPACE_PARENT,
};
use crate::restore::ActivationConflict;
use crate::store::agent_work::{Availability, Register};

pub(crate) const SERVER_ENV: &str = "SHUNT_SERVER";
pub(crate) const DEFAULT_ORIGIN: &str = "http://127.0.0.1:3000";

/// Preserve just the proxy environment across otherwise isolated launches.
pub(crate) fn proxy_environment() -> impl Iterator<Item = (&'static str, OsString)> {
    [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ]
    .into_iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

static SELECTED_INSTANCE: std::sync::OnceLock<Option<crate::deployment::Id>> =
    std::sync::OnceLock::new();

pub(crate) fn select_instance(instance: Option<crate::deployment::Id>) -> Result<()> {
    SELECTED_INSTANCE
        .set(instance)
        .map_err(|_| anyhow::anyhow!("instance selector was configured twice"))
}

pub(crate) fn qualify_instance(instance: &crate::deployment::Id, path: String) -> Result<String> {
    ensure!(
        SELECTED_INSTANCE.get().and_then(Option::as_ref).is_none(),
        "use the qualified project reference without a separate instance selector"
    );
    Ok(format!("/instances/{instance}{path}"))
}

#[derive(Clone)]
pub struct Api {
    client: Client,
    endpoint: String,
}

impl Api {
    pub fn new(endpoint: &str) -> Result<Self> {
        Self::with_io_timeout(endpoint, None)
    }

    pub(crate) fn with_io_timeout(endpoint: &str, timeout: Option<Duration>) -> Result<Self> {
        let endpoint = canonical_origin(endpoint)?;
        Ok(Self {
            client: Client::builder()
                .redirect(Policy::none())
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(3))
                .build()?,
            endpoint,
        })
    }

    pub fn request(&self, method: reqwest::Method, path: &str, key: &str) -> RequestBuilder {
        use crate::api_key::Kind;
        let url = match (
            SELECTED_INSTANCE.get().and_then(Option::as_ref),
            Kind::of(key),
        ) {
            (Some(instance), Some(Kind::Owner | Kind::Integration))
                if !path.starts_with("/v1/runner") && !path.starts_with("/v1/member-keys") =>
            {
                format!("{}/instances/{instance}{path}", self.endpoint)
            }
            _ => format!("{}{path}", self.endpoint),
        };
        self.client.request(method, url).bearer_auth(key)
    }

    pub(crate) fn list_instances(&self, key: &str) -> Result<Vec<u8>> {
        let url = format!("{}{}", self.endpoint, crate::deployment::INSTANCES_PATH);
        request(self.client.get(url).bearer_auth(key))
    }

    pub fn get(&self, path: &str, key: &str) -> RequestBuilder {
        self.request(reqwest::Method::GET, path, key)
    }

    pub fn post(&self, path: &str, key: &str, body: &impl Serialize) -> RequestBuilder {
        self.request(reqwest::Method::POST, path, key).json(body)
    }
}

pub(crate) fn canonical_origin(endpoint: &str) -> Result<String> {
    let url = Url::parse(endpoint)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTP or HTTPS origin"
    );
    Ok(url.origin().ascii_serialization())
}

/// CLI calls have a finite retry budget so the caller can recover interactively.
pub fn request(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, rejected)
}

pub(crate) fn request_bounded(request: RequestBuilder, max_bytes: u64) -> Result<Vec<u8>> {
    send(request, Some(4), Some(max_bytes), rejected)
}

pub(crate) fn request_action(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, reject_action)
}

fn reject_action(response: Response) -> anyhow::Error {
    if response.status() != StatusCode::CONFLICT {
        return rejected(response);
    }
    #[derive(serde::Deserialize)]
    struct GateRejection {
        artifact_gates: Vec<shunt::artifact_gate::GateCheck>,
    }
    let mut body = Vec::new();
    if response.take(16 * 1024).read_to_end(&mut body).is_ok()
        && let Ok(details) = serde_json::from_slice::<GateRejection>(&body)
        && let Ok(gates) = serde_json::to_string(&details.artifact_gates)
    {
        return anyhow::anyhow!(
            "Shunt request rejected (HTTP 409). Attach or reaffirm matching evidence for unmet gates, inspect again, and supply the current versions in order. {gates}"
        );
    }
    anyhow::anyhow!("Shunt request rejected (HTTP 409)")
}

pub(crate) fn request_runner_activity(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), Some(32 * 1024), |response| {
        if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
            anyhow::anyhow!(
                "Shunt request rejected (HTTP 422). Omit --after to start runner activity again."
            )
        } else {
            rejected(response)
        }
    })
}

pub(crate) fn request_issue_move(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, |response| {
        rejected_issue_selection(response, true)
    })
}

pub(crate) fn request_project_archive(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, |response| {
        reject_conflict_detail(response, 128, |reason| {
            matches!(
                reason,
                "pause project pickup before archiving"
                    | "project has a live claim"
                    | "project has a pending reservation"
                    | "project has a running agent"
                    | "project is awaiting verified stop"
                    | "stale project archive revision"
                    | "archive revision exhausted"
                    | "dispatch held after restore"
            )
        })
    })
}

pub(crate) fn request_workflow_retirement(
    request: RequestBuilder,
    id: uuid::Uuid,
) -> Result<Vec<u8>> {
    let prefix = format!("cannot retire workflow {id}: referenced by ");
    send(
        request,
        Some(4),
        Some(shunt::workflow_graph::MAX_WORKFLOW_EDIT_BYTES as u64),
        |response| reject_conflict_detail(response, 512, |reason| reason.starts_with(&prefix)),
    )
}

pub(crate) fn request_issue_selection(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, |response| {
        rejected_issue_selection(response, false)
    })
}

fn rejected_issue_selection(response: Response, move_command: bool) -> anyhow::Error {
    use shunt_api::issues::{AmbiguousWorkflow, WORKFLOW_CANDIDATE_LIMIT};

    if response.status() != StatusCode::CONFLICT {
        return rejected(response);
    }
    let mut reason = String::new();
    if response.take(513).read_to_string(&mut reason).is_ok() && reason.len() <= 512 {
        if let Ok(AmbiguousWorkflow {
            workflow_candidates,
        }) = serde_json::from_str(&reason)
            && (2..=WORKFLOW_CANDIDATE_LIMIT).contains(&workflow_candidates.len())
            && workflow_candidates.windows(2).all(|pair| pair[0] < pair[1])
        {
            let candidates = workflow_candidates
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return anyhow::anyhow!(
                "Shunt request rejected (HTTP 409): workflow name is ambiguous; use a workflow UUID ({candidates})"
            );
        }
        if (move_command && reason == shunt::protocol::STALE_ISSUE_MOVE)
            || matches!(
                reason.as_str(),
                "workflow has no state with that name" | "state name is ambiguous; use its UUID"
            )
        {
            return anyhow::anyhow!(
                "Shunt request rejected (HTTP 409): {}",
                reason.escape_debug()
            );
        }
    }
    anyhow::anyhow!("Shunt request rejected (HTTP 409)")
}

fn reject_conflict_detail(
    response: Response,
    limit: u64,
    allowed: impl FnOnce(&str) -> bool,
) -> anyhow::Error {
    if response.status() != StatusCode::CONFLICT {
        return rejected(response);
    }
    let mut reason = String::new();
    if response.take(limit + 1).read_to_string(&mut reason).is_ok()
        && reason.len() as u64 <= limit
        && allowed(&reason)
    {
        return anyhow::anyhow!(
            "Shunt request rejected (HTTP 409): {}",
            reason.escape_debug()
        );
    }
    anyhow::anyhow!("Shunt request rejected (HTTP 409)")
}

pub fn request_restore_activation(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4), None, |mut response| {
        if response.status() == StatusCode::CONFLICT
            && let Some(reason) = ActivationConflict::read(&mut response)
        {
            let help = match reason {
                ActivationConflict::StaleIdentity => {
                    "The restore ID is no longer current. Run `shunt restore status` against the same server."
                }
                ActivationConflict::UnresolvedWork => {
                    "Restore is still held. Reconcile outstanding reservations and obtain any required verified stop from the supervising runner before retrying."
                }
            };
            return rejected(response).context(help);
        }
        rejected(response)
    })
}

/// The live executor owns this request until acknowledgement or permanent rejection.
/// Retrying a cloned, already encoded body keeps an ambiguous write replayable.
pub fn until_acknowledged(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, None, None, rejected)
}

pub(crate) fn until_acknowledged_run_launch(request: RequestBuilder) -> Result<(Vec<u8>, bool)> {
    send_with_metadata(request, None, None, rejected, |response| {
        response
            .headers()
            .get(RUN_LOG_STREAM_HEADER)
            .is_some_and(|value| value.as_bytes() == RUN_LOG_STREAM_VERSION.as_bytes())
    })
}

fn rejected(response: Response) -> anyhow::Error {
    anyhow::anyhow!(
        "Shunt request rejected (HTTP {})",
        response.status().as_u16()
    )
}

fn send(
    request: RequestBuilder,
    limit: Option<usize>,
    max_bytes: Option<u64>,
    rejection: impl FnOnce(Response) -> anyhow::Error,
) -> Result<Vec<u8>> {
    send_with_metadata(request, limit, max_bytes, rejection, |_| ()).map(|(body, ())| body)
}

fn send_with_metadata<T>(
    request: RequestBuilder,
    limit: Option<usize>,
    max_bytes: Option<u64>,
    rejection: impl FnOnce(Response) -> anyhow::Error,
    metadata: impl Fn(&Response) -> T,
) -> Result<(Vec<u8>, T)> {
    let mut delay = Duration::from_millis(100);
    let request = request.timeout(Duration::from_secs(10));
    for attempt in 1.. {
        let response = request
            .try_clone()
            .context("request body cannot be replayed")?
            .send();
        match response {
            Ok(response) if response.status().is_success() => {
                let information = metadata(&response);
                if let Some(max_bytes) = max_bytes {
                    let mut body = Vec::new();
                    if response
                        .take(max_bytes.saturating_add(1))
                        .read_to_end(&mut body)
                        .is_ok()
                    {
                        ensure!(
                            body.len() as u64 <= max_bytes,
                            "Shunt response exceeds {max_bytes} bytes"
                        );
                        return Ok((body, information));
                    }
                } else if let Ok(body) = response.bytes() {
                    return Ok((body.to_vec(), information));
                }
            }
            Ok(response) => {
                let status = response.status();
                if !status.is_server_error()
                    && status != StatusCode::REQUEST_TIMEOUT
                    && status != StatusCode::TOO_MANY_REQUESTS
                {
                    return Err(rejection(response));
                }
            }
            Err(error) if error.is_builder() => bail!("invalid Shunt request"),
            Err(_) => (),
        }
        if limit == Some(attempt) {
            break;
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(2));
    }
    bail!("Shunt request did not receive a complete acknowledgement")
}

#[derive(clap::Args)]
#[command(subcommand_negates_reqs = true, args_conflicts_with_subcommands = true)]
pub(crate) struct RunnerConfig {
    #[command(subcommand)]
    control: Option<crate::runner_pickup::Command>,
    /// Read one runner and its named harness profiles from TOML.
    #[arg(long, conflicts_with_all = ["enabled_agents", "command"])]
    config: Option<PathBuf>,
    /// Enable pickup in an instance or a project within it. Repeat to add scopes.
    #[arg(
        long = "enable-agent",
        value_name = "INSTANCE_ID[/PROJECT_ID]",
        required_unless_present = "config"
    )]
    enabled_agents: Vec<PickupScope>,
    /// Trusted local harness command and arguments.
    #[arg(last = true, required_unless_present = "config", num_args = 1..)]
    command: Vec<OsString>,
}

enum RunnerCommands {
    Direct(ExecutorConfig),
    Profiles(BTreeMap<String, ExecutorConfig>),
}

impl RunnerCommands {
    fn selected(&self, assignment: &Assignment) -> Result<&ExecutorConfig> {
        match self {
            Self::Direct(command) => {
                ensure!(
                    assignment.profile == "local",
                    "server selected an unknown direct profile"
                );
                Ok(command)
            }
            Self::Profiles(profiles) => profiles
                .get(&assignment.profile)
                .context("server selected an unconfigured runner profile"),
        }
    }
}

impl RunnerConfig {
    pub(crate) fn is_daemon(&self) -> bool {
        self.control.is_none()
    }

    pub(crate) fn run<'a>(self, endpoint: impl FnOnce() -> Result<&'a str>) -> Result<()> {
        if let Some(control) = self.control {
            return control.run(endpoint()?);
        }
        if let Some(path) = self.config {
            let config = crate::runner_config::read(&path)?;
            return runner(
                &config.url,
                config.key,
                config.declaration,
                RunnerCommands::Profiles(config.profiles),
            );
        }
        let config = ExecutorConfig {
            command: CommandConfig {
                command: self.command,
            },
            wrapper: None,
            workspace_parent: None,
        };
        config.validate()?;
        let declaration = direct_declaration(self.enabled_agents)?;
        runner(
            endpoint()?,
            crate::api_key::read()?,
            declaration,
            RunnerCommands::Direct(config),
        )
    }
}

fn direct_declaration(scopes: Vec<PickupScope>) -> Result<Declaration> {
    let fixed = shunt::protocol::FIXED_CHOICE;
    Declaration::profiles(
        1,
        vec![Group::profile(
            "local".into(),
            1,
            vec![Pair {
                model: fixed.model.into(),
                effort: fixed.effort.into(),
                harness: shunt::runner_declaration::LOCAL_COMMAND_HARNESS.into(),
            }],
            scopes,
        )],
    )
    .map_err(|e| anyhow::anyhow!("invalid runner declaration: {e:?}"))
}

// Write outside the executor control pipe. Keep each line short and write it
// as one record so concurrent supervisors can share a redirected stdout.
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum RunnerActivity<'a> {
    RunnerStarted {
        slots: usize,
    },
    RunnerConnected,
    RunnerConnectionRetry,
    RunnerDisconnected,
    RunnerSuperseded,
    RunnerConnectionRejected {
        status: u16,
    },
    RunnerStopped {
        outcome: &'static str,
    },
    CapacityHeld {
        run_id: Uuid,
    },
    RunAssigned {
        run_id: Uuid,
        profile: &'a str,
    },
    ExecutorSpawnFailed {
        run_id: Uuid,
        attempt: usize,
    },
    RunSupervisorFailed {
        run_id: Uuid,
    },
    RunHandoffFailed {
        run_id: Uuid,
    },
    ExecutionAnnounced {
        run_id: Uuid,
    },
    RunStopRequested {
        run_id: Uuid,
        reason: &'static str,
    },
    RunEnded {
        run_id: Uuid,
        outcome: &'static str,
        duration_ms: u64,
    },
}

fn runner_activity(activity: RunnerActivity<'_>) {
    #[derive(Serialize)]
    struct Record<'a> {
        timestamp_ms: u64,
        #[serde(flatten)]
        activity: RunnerActivity<'a>,
    }
    fn millis(duration: Duration) -> u64 {
        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
    }
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, millis);
    if let Ok(mut line) = serde_json::to_vec(&Record {
        timestamp_ms,
        activity,
    }) {
        line.push(b'\n');
        let mut stdout = io::stdout().lock();
        // An unavailable log sink must not change the supervision outcome.
        let _ = stdout.write_all(&line).and_then(|_| stdout.flush());
    }
}

fn run_ended(run_id: Uuid, outcome: &'static str, started: Instant) {
    runner_activity(RunnerActivity::RunEnded {
        run_id,
        outcome,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    });
}

fn runner(
    endpoint: &str,
    key: String,
    declaration: Declaration,
    config: RunnerCommands,
) -> Result<()> {
    let slots = usize::from(declaration.total_slots());
    ensure!(
        serde_json::to_vec(&declaration)?.len() <= 4096,
        "runner declaration exceeds 4 KiB"
    );
    crate::supervisor::enable()?;
    let api = Api::new(endpoint)?;
    crate::supervisor::stop_descendants().context("runner capacity held pending local stop")?;
    runner_activity(RunnerActivity::RunnerStarted { slots });
    let result = run_runner(api, key, declaration, config, slots);
    runner_activity(RunnerActivity::RunnerStopped {
        outcome: if result.is_ok() { "stopped" } else { "failed" },
    });
    result
}

fn run_runner(
    api: Api,
    key: String,
    declaration: Declaration,
    config: RunnerCommands,
    slots: usize,
) -> Result<()> {
    // A fresh daemon may assume its settled predecessors have stopped.
    // Stream reconnects within this daemon do not repeat startup recovery.
    let holds = until_acknowledged(api.post("/v1/runner/holds", &key, &()))?;
    for id in serde_json::from_slice::<Vec<Uuid>>(&holds)? {
        runner_activity(RunnerActivity::CapacityHeld { run_id: id });
        eprintln!("runner capacity held for {id}: local stop evidence unavailable");
    }

    // Availability does not reserve a run. Only this thread registers launches
    // and supervises the resulting children.
    let (send, availability) = sync_channel(1);
    let stream_api = api.clone();
    let stream_key = key.clone();
    let listener = std::thread::spawn(move || {
        listen(stream_api, stream_key, &declaration, |ready| {
            match send.try_send(ready) {
                Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
                Err(TrySendError::Disconnected(_)) => bail!("runner handoff stopped"),
            }
        })
    });
    if slots > 1 {
        supervise_concurrently(&api, &key, &config, availability, slots)?;
    } else {
        for available in availability {
            crate::supervisor::stop_descendants()
                .context("runner capacity held pending local stop")?;
            let Some(assignment) = register(&api, &key, available) else {
                continue;
            };
            let profile = config.selected(&assignment)?;
            runner_activity(RunnerActivity::RunAssigned {
                run_id: assignment.run_id,
                profile: &assignment.profile,
            });
            run_assignment(&api, &key, profile, &assignment, None)?;
        }
    }
    listener
        .join()
        .map_err(|_| anyhow::anyhow!("runner stream thread failed"))?
}

fn register(api: &Api, key: &str, available: Availability) -> Option<Assignment> {
    let registration = Register {
        request: Uuid::new_v4(),
        available,
    };
    let result = request(api.post("/v1/agent-launches", key, &registration)).and_then(|bytes| {
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid runner assignment"))
    });
    match result {
        Ok(assignment) => Some(assignment),
        Err(error) => {
            eprintln!("agent launch unavailable: {error}");
            None
        }
    }
}

fn run_assignment(
    api: &Api,
    key: &str,
    config: &ExecutorConfig,
    assignment: &Assignment,
    parent: Option<u32>,
) -> Result<()> {
    let started = Instant::now();
    let Some((child, capture)) = (0..3).find_map(|attempt| {
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(200));
        }
        if parent.is_some_and(|pid| !crate::supervisor::has_parent(pid)) {
            return None;
        }
        let target = ExecutorTarget {
            project: &assignment.project,
            workflow: &assignment.workflow,
            state: &assignment.state,
        };
        match spawn_executor(api, config, assignment, Some(target)) {
            Ok(spawned) => Some(spawned),
            Err(error) => {
                runner_activity(RunnerActivity::ExecutorSpawnFailed {
                    run_id: assignment.run_id,
                    attempt: attempt + 1,
                });
                eprintln!("executor spawn failed for {}: {error:#}", assignment.run_id);
                None
            }
        }
    }) else {
        let outcome = if parent.is_some_and(|pid| !crate::supervisor::has_parent(pid)) {
            "runner_lost"
        } else {
            "executor_spawn_failed"
        };
        run_ended(assignment.run_id, outcome, started);
        return Ok(());
    };
    // A handoff can fail before stop is proved. Do not remove files that
    // could still be in use by an unconfirmed executor.
    let capture = capture.keep();
    let outcome = match handoff(child, api, key, assignment, &capture, parent) {
        Ok(outcome) => outcome,
        Err(error) => {
            runner_activity(RunnerActivity::RunHandoffFailed {
                run_id: assignment.run_id,
            });
            eprintln!("executor handoff failed: {error}");
            if capture.exists() {
                eprintln!("usage capture retained at {}", capture.display());
            }
            // This reaper owns only this assignment. Clean up even if the
            // handoff failed before we could associate an execution nonce.
            crate::supervisor::stop_descendants().context("cleanup after ambiguous handoff")?;
            run_ended(assignment.run_id, "handoff_failed", started);
            return Err(error);
        }
    };
    run_ended(assignment.run_id, outcome, started);
    Ok(())
}

pub(crate) const SUPERVISE_RUN: &str = "--supervise-local-run";
const SUPERVISION_LIMIT: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Supervision<C> {
    parent: u32,
    runner_key: String,
    assignment: Assignment,
    config: C,
}

fn bounded_input(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "runner input exceeds size limit"
    );
    Ok(bytes)
}

pub(crate) fn supervise_local_run() -> Result<()> {
    let work: Supervision<ExecutorConfig> = serde_json::from_slice(&bounded_input(
        std::io::stdin().lock(),
        SUPERVISION_LIMIT as u64,
    )?)
    .map_err(|_| anyhow::anyhow!("invalid supervisor handoff"))?;
    work.config.validate()?;
    ensure!(
        crate::supervisor::has_parent(work.parent),
        "runner exited before its supervisor started"
    );
    crate::supervisor::enable()?;
    let endpoint = std::env::var(SERVER_ENV)?;
    let api = Api::new(&endpoint)?;
    run_assignment(
        &api,
        &work.runner_key,
        &work.config,
        &work.assignment,
        Some(work.parent),
    )
}

fn spawn_supervisor(
    api: &Api,
    key: &str,
    config: &ExecutorConfig,
    assignment: Assignment,
) -> Result<Child> {
    let work = Supervision {
        parent: std::process::id(),
        runner_key: key.to_owned(),
        assignment,
        config,
    };
    let bytes = serde_json::to_vec(&work)?;
    ensure!(
        bytes.len() <= SUPERVISION_LIMIT,
        "supervisor handoff exceeds limit"
    );
    let mut child = Command::new(std::env::current_exe()?)
        .env_clear()
        .envs(proxy_environment())
        .env("PATH", crate::path())
        .env(SERVER_ENV, &api.endpoint)
        .arg(SUPERVISE_RUN)
        .stdin(Stdio::piped())
        .spawn()
        .context("start per-run supervisor")?;
    let mut input = child.stdin.take().context("open supervisor handoff")?;
    if let Err(e) = input.write_all(&bytes) {
        drop(input);
        let _ = child.wait();
        return Err(e).context("send supervisor handoff");
    }
    Ok(child)
}

fn supervise_concurrently(
    api: &Api,
    key: &str,
    config: &RunnerCommands,
    offers: Receiver<Availability>,
    slots: usize,
) -> Result<()> {
    let mut children: Vec<(Child, Uuid)> = Vec::new();
    let mut closed = false;
    let mut lost = None;
    loop {
        let mut i = 0;
        while i < children.len() {
            match children[i].0.try_wait()? {
                Some(status) => {
                    let (mut child, run_id) = children.swap_remove(i);
                    child.wait()?;
                    if !status.success() {
                        runner_activity(RunnerActivity::RunSupervisorFailed { run_id });
                        lost = Some(anyhow::anyhow!(
                            "a per-run supervisor exited without a confirmed stop"
                        ));
                    }
                }
                None => i += 1,
            }
        }
        if lost.is_some() {
            let protected: Vec<_> = children.iter().map(|(child, _)| child.id()).collect();
            crate::supervisor::stop_adopted(&protected)?;
        }
        if closed || lost.is_some() {
            if children.is_empty() {
                // Only now is process-wide reaping safe. Any recovered orphan
                // still cannot prove the exact failed supervisor's stop.
                crate::supervisor::stop_descendants()?;
                return lost.map_or(Ok(()), Err);
            }
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }
        if children.len() >= slots {
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }
        match offers.recv_timeout(Duration::from_millis(100)) {
            Ok(offer) => {
                let Some(assignment) = register(api, key, offer) else {
                    continue;
                };
                let profile = config.selected(&assignment)?;
                let run_id = assignment.run_id;
                runner_activity(RunnerActivity::RunAssigned {
                    run_id,
                    profile: &assignment.profile,
                });
                match spawn_supervisor(api, key, profile, assignment) {
                    Ok(child) => children.push((child, run_id)),
                    Err(error) => {
                        runner_activity(RunnerActivity::RunSupervisorFailed { run_id });
                        lost = Some(error);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => closed = true,
        }
    }
}

fn listen(
    api: Api,
    key: String,
    declaration: &Declaration,
    mut offer: impl FnMut(Availability) -> Result<()>,
) -> Result<()> {
    let mut retrying = false;
    loop {
        let response = api.post("/v1/work-availability", &key, declaration).send();
        match response {
            Ok(r) if r.status() == StatusCode::OK => {
                runner_activity(RunnerActivity::RunnerConnected);
                retrying = false;
                match receive(r, &mut offer) {
                    Ok(StreamEnd::Superseded) => {
                        runner_activity(RunnerActivity::RunnerSuperseded);
                        return Ok(());
                    }
                    Ok(StreamEnd::Disconnected) => (),
                    Err(_) => eprintln!("assignment stream interrupted"),
                }
                runner_activity(RunnerActivity::RunnerDisconnected);
            }
            Ok(r) if r.status().is_client_error() => {
                let status = r.status().as_u16();
                runner_activity(RunnerActivity::RunnerConnectionRejected { status });
                bail!("runner connection rejected (HTTP {status})")
            }
            _ if !retrying => {
                runner_activity(RunnerActivity::RunnerConnectionRetry);
                retrying = true;
            }
            _ => (),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

enum StreamEnd {
    Disconnected,
    Superseded,
}
fn receive(
    response: Response,
    offer: &mut impl FnMut(Availability) -> Result<()>,
) -> Result<StreamEnd> {
    let mut reader = BufReader::new(response);
    let mut line = String::new();
    let mut pending = None;
    loop {
        line.clear();
        let n = Read::by_ref(&mut reader).take(8193).read_line(&mut line)?;
        if n == 0 {
            return Ok(StreamEnd::Disconnected);
        }
        ensure!(
            n <= 8192 && line.ends_with('\n'),
            "incomplete assignment frame"
        );
        let line = line.trim_end_matches(['\r', '\n']);
        if line == ": superseded" {
            return Ok(StreamEnd::Superseded);
        }
        if let Some(data) = line.strip_prefix("data:") {
            ensure!(pending.is_none(), "unexpected multiline assignment");
            pending = Some(serde_json::from_str::<Availability>(data.trim_start())?);
        } else if line.is_empty()
            && let Some(assignment) = pending.take()
        {
            offer(assignment)?;
        }
    }
}

struct ExecutorTarget<'a> {
    project: &'a str,
    workflow: &'a str,
    state: &'a str,
}

fn executor_command(
    binary: &Path,
    endpoint: &str,
    capture: &Path,
    config: &ExecutorConfig,
    run_key: &str,
    target: Option<ExecutorTarget<'_>>,
) -> Result<Command> {
    config.validate()?;
    ensure!(
        crate::api_key::Kind::of(run_key) == Some(crate::api_key::Kind::Run),
        "executor assignment does not contain a run key"
    );
    let mut command = if let Some(wrapper) = &config.wrapper {
        let (program, args) = wrapper.split_first().context("executor wrapper is empty")?;
        ensure!(
            target.is_some(),
            "executor wrapper requires an assignment target"
        );
        let mut command = Command::new(program);
        command.args(args);
        command
    } else {
        let mut command = Command::new(binary);
        command.args(["execute", "--"]);
        command
    };
    command
        .env_clear()
        .envs(proxy_environment())
        .env("PATH", crate::path())
        .env(USAGE_PARENT, capture)
        .env(SERVER_ENV, endpoint)
        .env(crate::api_key::ENV, run_key);
    if let Some(parent) = &config.workspace_parent {
        command.env(WORKSPACE_PARENT, parent);
    }
    if let Some(target) = target {
        command
            .env("SHUNT_PROJECT", target.project)
            .env("SHUNT_WORKFLOW", target.workflow)
            .env("SHUNT_STATE", target.state);
    }
    command
        .args(&config.command.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    Ok(command)
}

fn spawn_executor(
    api: &Api,
    config: &ExecutorConfig,
    assignment: &Assignment,
    target: Option<ExecutorTarget<'_>>,
) -> Result<(Child, tempfile::TempDir)> {
    let temp =
        std::path::absolute(std::env::temp_dir()).context("resolve runner temp directory")?;
    let capture = tempfile::Builder::new()
        .prefix(&format!("shunt-usage-{}-", assignment.run_id))
        .tempdir_in(temp)
        .context("create runner usage directory")?;
    let child = executor_command(
        &std::env::current_exe()?,
        &api.endpoint,
        capture.path(),
        config,
        &assignment.run_key,
        target,
    )?
    .spawn()
    .context("start executor process")?;
    Ok((child, capture))
}

fn before_execution_deadline(deadline: Instant, parent: Option<u32>) -> Result<()> {
    ensure!(
        parent.is_none_or(crate::supervisor::has_parent),
        "runner exited before executor admission"
    );
    ensure!(
        Instant::now() < deadline,
        "executor admission handshake timed out"
    );
    Ok(())
}

struct ExecutorControl {
    pipe: ChildStdout,
    // One 36-byte ASCII UUID and its newline, including any bytes
    // already read before a timeout or parent-loss decision.
    line: [u8; 37],
    size: usize,
}

impl ExecutorControl {
    fn open(child: &mut Child) -> Result<Self> {
        let pipe = child.stdout.take().context("open executor control pipe")?;
        #[cfg(unix)]
        rustix::io::ioctl_fionbio(&pipe, true)?;
        Ok(Self {
            pipe,
            line: [0; 37],
            size: 0,
        })
    }

    fn parse(&self) -> Result<Option<Uuid>> {
        if let Some(end) = self.line[..self.size]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            ensure!(end == 36, "invalid executor control line");
            let nonce = std::str::from_utf8(&self.line[..end])?;
            return Ok(Some(
                Uuid::parse_str(nonce).context("invalid executor control line")?,
            ));
        }
        ensure!(self.size < self.line.len(), "invalid executor control line");
        Ok(None)
    }

    fn try_nonce(&mut self) -> Result<Option<Uuid>> {
        if let Some(nonce) = self.parse()? {
            return Ok(Some(nonce));
        }
        match self.pipe.read(&mut self.line[self.size..]) {
            Ok(0) => bail!("executor control pipe closed before admission"),
            Ok(count) => {
                self.size += count;
                self.parse()
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Call only after this reaper has verified that the whole local tree
    /// stopped. Never block, synthesize a nonce, or scan for a later line.
    fn drain_stopped_nonce(&mut self) -> Option<Uuid> {
        for _ in 0..self.line.len() {
            match self.try_nonce() {
                Ok(Some(nonce)) => return Some(nonce),
                Ok(None) => (),
                Err(_) => return None,
            }
        }
        None
    }
}

fn initial_execution(
    child: &mut Child,
    control: &mut ExecutorControl,
    launch: &ExecutorInput,
    parent: Option<u32>,
    timeout: Duration,
) -> Result<Uuid> {
    let bytes = serde_json::to_vec(launch)?;
    let mut pending = bytes.as_slice();
    let mut input = child.stdin.take().context("open executor handoff")?;

    // The outer wrapper is allowed to delay both reading stdin and exec.
    // Bound the whole exchange, including time before it reads anything.
    #[cfg(unix)]
    rustix::io::ioctl_fionbio(&input, true)?;
    #[cfg(not(unix))]
    bail!("executor supervision requires Unix pipes");

    let deadline = Instant::now() + timeout;
    let pause = Duration::from_millis(10);
    while !pending.is_empty() {
        before_execution_deadline(deadline, parent)?;
        match input.write(pending) {
            Ok(0) => bail!("executor did not receive its launch input"),
            Ok(count) => pending = &pending[count..],
            // Preserve the chance to read a nonce already announced before
            // the executor closed stdin.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(pause);
            }
            Err(error) => return Err(error.into()),
        }
    }
    drop(input);

    loop {
        before_execution_deadline(deadline, parent)?;
        if let Some(nonce) = control.try_nonce()? {
            return Ok(nonce);
        }
        std::thread::sleep(pause);
    }
}

fn handoff(
    mut child: Child,
    api: &Api,
    runner_key: &str,
    assignment: &Assignment,
    capture: &Path,
    parent: Option<u32>,
) -> Result<&'static str> {
    let mut control = ExecutorControl::open(&mut child)?;
    let execution = match initial_execution(
        &mut child,
        &mut control,
        &ExecutorInput::from(assignment),
        parent,
        Duration::from_secs(10),
    ) {
        Ok(id) => {
            runner_activity(RunnerActivity::ExecutionAnnounced {
                run_id: assignment.run_id,
            });
            Some(id)
        }
        Err(error) => {
            eprintln!("executor did not announce an execution ID: {error}");
            None
        }
    };
    let route = format!("/v1/runs/{}/ownership", assignment.run_id);
    let report = |id, observation| {
        api.post(
            &route,
            runner_key,
            &OwnershipReport {
                execution_id: id,
                observation,
            },
        )
    };
    let mut stop_reason = None;
    let status = if let Some(id) = execution {
        let mut next_renewal = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if parent.is_some_and(|pid| !crate::supervisor::has_parent(pid)) {
                stop_reason = Some("runner_lost");
                runner_activity(RunnerActivity::RunStopRequested {
                    run_id: assignment.run_id,
                    reason: "runner_lost",
                });
                child.kill()?;
                break child.wait()?;
            }
            if Instant::now() >= next_renewal {
                let response = report(id, Ownership::Live)
                    .timeout(Duration::from_secs(2))
                    .send();
                if let Ok(response) = response
                    && response.status().is_success()
                    && response.json::<Directive>().ok() == Some(Directive::Stop)
                {
                    stop_reason = Some("server_requested");
                    runner_activity(RunnerActivity::RunStopRequested {
                        run_id: assignment.run_id,
                        reason: "server_requested",
                    });
                    // Child still pins the numeric PID until it is reaped.
                    child.kill()?;
                    break child.wait()?;
                }
                next_renewal = Instant::now() + Duration::from_secs(20);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    } else {
        // Stop the process before attempting to recover any buffered
        // control record. Never report stop for a guessed owner.
        child.kill()?;
        child.wait()?
    };

    if let Some(id) = execution
        && !status.success()
    {
        // Keep the stop path independent of the availability of the server.
        let _ = report(id, Ownership::Exited)
            .timeout(Duration::from_secs(2))
            .send();
    }
    crate::supervisor::stop_descendants().context("runner capacity held pending local stop")?;
    if let Err(error) = std::fs::remove_dir_all(capture)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "could not remove usage capture at {}: {error}",
            capture.display()
        );
    }
    // The executor may have written its ID just before the deadline or
    // parent-loss decision. Recover only a complete first record, and only
    // after local stop was independently proved.
    if let Some(id) = execution.or_else(|| control.drain_stopped_nonce()) {
        // Stopped also carries the exit evidence if the preceding report
        // was lost. Hold this slot until the exact report is acknowledged.
        loop {
            let reply = until_acknowledged(report(id, Ownership::Stopped))?;
            match serde_json::from_slice::<Directive>(&reply)? {
                Directive::Stop => break,
                Directive::AwaitAdmission => std::thread::sleep(Duration::from_secs(1)),
                Directive::Continue => bail!("server did not confirm local stop"),
            }
        }
    }
    // Executor failure does not undo the verified local cleanup and
    // exact stop acknowledgment above.
    if !status.success() {
        eprintln!("executor did not acknowledge completion");
    }
    Ok(if execution.is_none() {
        "execution_not_announced"
    } else if let Some(reason) = stop_reason {
        reason
    } else if status.success() {
        "executor_acknowledged"
    } else {
        "executor_failed"
    })
}

#[cfg(all(test, unix))]
mod executor_handoff_tests {
    use super::*;

    fn input() -> ExecutorInput {
        ExecutorInput {
            run_id: Uuid::nil(),
            model: "test-model".to_owned(),
            effort: "fixed".to_owned(),
        }
    }

    #[test]
    fn trusted_wrapper_receives_only_run_key_and_frozen_target() {
        let script = r#"
test "$SHUNT_API_KEY" = sk-shr-wrapper-fixture
test "$SHUNT_SERVER" = http://127.0.0.1:34343
test "$SHUNT_PROJECT" = work/ops
test "$SHUNT_WORKFLOW" = 'Review workflow'
test "$SHUNT_STATE" = 'Ready for review'
test "$SHUNT_EXECUTOR_USAGE_PARENT" = /tmp/uncreated-usage-fixture
test -z "${HOME+x}"
test "$#" = 5
test "$1" = /container/shunt
test "$2" = execute
test "$3" = --
test "$4" = /bin/true
test "$5" = 'a single argument'
payload=$(/bin/cat)
test "$payload" = '{"run_id":"00000000-0000-0000-0000-000000000000","model":"test-model","effort":"fixed"}'
printf '%s\n' '47c36ffa-0ffe-4898-b877-2dc2ba48d298'
"#;
        let config = ExecutorConfig {
            command: CommandConfig {
                command: ["/bin/true", "a single argument"].map(Into::into).to_vec(),
            },
            workspace_parent: None,
            wrapper: Some(
                [
                    "/bin/sh",
                    "-ec",
                    script,
                    "fixture",
                    "/container/shunt",
                    "execute",
                    "--",
                ]
                .map(Into::into)
                .to_vec(),
            ),
        };
        let target = ExecutorTarget {
            project: "work/ops",
            workflow: "Review workflow",
            state: "Ready for review",
        };
        let mut child = executor_command(
            Path::new("/absolute/shunt"),
            "http://127.0.0.1:34343",
            Path::new("/tmp/uncreated-usage-fixture"),
            &config,
            "sk-shr-wrapper-fixture",
            Some(target),
        )
        .unwrap()
        .spawn()
        .unwrap();

        let mut control = ExecutorControl::open(&mut child).unwrap();
        let got = initial_execution(
            &mut child,
            &mut control,
            &input(),
            None,
            Duration::from_secs(2),
        );
        if got.is_err() {
            let _ = child.kill();
        }
        assert!(child.wait().unwrap().success());
        assert_eq!(
            got.unwrap(),
            Uuid::parse_str("47c36ffa-0ffe-4898-b877-2dc2ba48d298").unwrap()
        );
    }

    #[test]
    fn default_executor_uses_the_running_binary_and_execute_separator() {
        let config = ExecutorConfig {
            command: CommandConfig {
                command: ["/bin/true", "--harness-flag", "a single argument"]
                    .map(Into::into)
                    .to_vec(),
            },
            wrapper: None,
            workspace_parent: None,
        };
        let command = executor_command(
            Path::new("/absolute/shunt"),
            "http://127.0.0.1:34343",
            Path::new("/tmp/uncreated-usage-fixture"),
            &config,
            "sk-shr-fixture",
            None,
        )
        .unwrap();
        assert_eq!(command.get_program(), "/absolute/shunt");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "execute",
                "--",
                "/bin/true",
                "--harness-flag",
                "a single argument"
            ]
        );
    }

    #[test]
    fn wrapper_must_have_a_target_and_a_run_credential() {
        let config = ExecutorConfig {
            command: CommandConfig {
                command: vec!["/bin/true".into()],
            },
            wrapper: Some(vec!["/bin/true".into()]),
            workspace_parent: None,
        };
        for (key, error) in [
            ("sk-shn-fixture", "does not contain a run key"),
            ("sk-shr-fixture", "requires an assignment target"),
        ] {
            let err = executor_command(
                Path::new("/absolute/shunt"),
                "http://127.0.0.1:34343",
                Path::new("/tmp/uncreated-usage-fixture"),
                &config,
                key,
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains(error));
        }
    }

    #[test]
    fn a_stalled_executor_cannot_block_the_control_handshake() {
        let mut stalled = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sibling = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let mut control = ExecutorControl::open(&mut stalled).unwrap();
        let got = initial_execution(
            &mut stalled,
            &mut control,
            &input(),
            None,
            Duration::from_millis(75),
        );
        stalled.kill().unwrap();
        stalled.wait().unwrap();
        let sibling_running = sibling.try_wait().unwrap().is_none();
        sibling.kill().unwrap();
        sibling.wait().unwrap();

        assert!(got.unwrap_err().to_string().contains("timed out"));
        assert!(control.drain_stopped_nonce().is_none());
        assert!(sibling_running);
    }

    #[test]
    fn a_missing_supervisor_parent_cannot_block_the_control_handshake() {
        let mut stalled = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut control = ExecutorControl::open(&mut stalled).unwrap();
        let obtained = initial_execution(
            &mut stalled,
            &mut control,
            &input(),
            Some(u32::MAX),
            Duration::from_secs(30),
        );
        stalled.kill().unwrap();
        stalled.wait().unwrap();

        assert!(obtained.unwrap_err().to_string().contains("runner exited"));
    }
    #[test]
    fn stop_recovery_preserves_valid_buffered_nonce_without_resyncing() {
        const VALID: &str = "47c36ffa-0ffe-4898-b877-2dc2ba48d298";
        let expected = Uuid::parse_str(VALID).unwrap();
        let cases = [
            (format!("{VALID}\n"), 0, Some(expected)),
            (format!("{VALID}\n"), 17, Some(expected)),
            (format!("invalid\n{VALID}\n"), 0, None),
            (VALID.to_owned(), 0, None),
        ];
        for (payload, partial, expected) in cases {
            let fixture = tempfile::tempdir().unwrap();
            let marker = fixture.path().join("written");
            let mut wrapper = Command::new("/bin/sh")
                .args([
                    "-ec",
                    r#"printf '%s' "$1"; : >"$2"; exec /bin/sleep 30"#,
                    "fixture",
                ])
                .arg(payload)
                .arg(&marker)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut control = ExecutorControl::open(&mut wrapper).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !marker.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let buffered = marker.exists();
            if buffered && partial != 0 {
                // Simulate an earlier nonblocking read that consumed only the prefix.
                control
                    .pipe
                    .read_exact(&mut control.line[..partial])
                    .unwrap();
                control.size = partial;
            }
            let initial = initial_execution(
                &mut wrapper,
                &mut control,
                &input(),
                Some(u32::MAX),
                Duration::from_secs(30),
            );
            wrapper.kill().unwrap();
            wrapper.wait().unwrap();

            assert!(buffered, "wrapper did not write its control record");
            assert!(initial.unwrap_err().to_string().contains("runner exited"));
            assert_eq!(control.drain_stopped_nonce(), expected);
        }
    }
}
