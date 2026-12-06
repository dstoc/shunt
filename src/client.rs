use std::io::{BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
use shunt::runner_declaration::{Declaration, EnabledAgent};

use crate::executor::{CommandConfig, USAGE_PARENT};
use crate::restore::ActivationConflict;
use crate::store::agent_work::{Availability, Register};

pub(crate) const SERVER_ENV: &str = "SHUNT_SERVER";
pub(crate) const DEFAULT_ORIGIN: &str = "http://127.0.0.1:3000";

static SELECTED_INSTANCE: std::sync::OnceLock<Option<crate::deployment::Id>> =
    std::sync::OnceLock::new();

pub(crate) fn select_instance(instance: Option<crate::deployment::Id>) -> Result<()> {
    SELECTED_INSTANCE
        .set(instance)
        .map_err(|_| anyhow::anyhow!("instance selector was configured twice"))
}

#[derive(Clone)]
pub struct Api {
    client: Client,
    endpoint: String,
}

impl Api {
    pub fn new(endpoint: &str) -> Result<Self> {
        let endpoint = canonical_origin(endpoint)?;
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .timeout(None)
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
        send(
            self.client.get(url).bearer_auth(key),
            Some(4),
            None,
            |response| {
                if response.status() == StatusCode::NOT_FOUND {
                    rejected(response).context("Instance listing requires a Shunt deployment.")
                } else {
                    rejected(response)
                }
            },
        )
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
        url.scheme() == "http"
            && url.host_str().is_some_and(|h| h
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected a loopback HTTP origin"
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
        reject_conflict_detail(response, 128, |reason| {
            reason == shunt::protocol::STALE_ISSUE_MOVE
        })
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
    let mut delay = Duration::from_millis(100);
    let request = request.timeout(Duration::from_secs(10));
    for attempt in 1.. {
        let response = request
            .try_clone()
            .context("request body cannot be replayed")?
            .send();
        match response {
            Ok(response) if response.status().is_success() => {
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
                        return Ok(body);
                    }
                } else if let Ok(body) = response.bytes() {
                    return Ok(body.to_vec());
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
    /// Enable pickup in this scope. Repeat to add scopes.
    #[arg(
        long = "enable-agent",
        value_name = "[INSTANCE_ID/]PROJECT_ID/WORKFLOW_UUID/STATE_UUID"
    )]
    enabled_agents: Vec<EnabledAgent>,
    /// Read local capabilities and slot limits from a declaration file.
    #[arg(long, conflicts_with = "enabled_agents")]
    declaration: Option<PathBuf>,
    #[command(flatten)]
    command: CommandConfig,
}

impl RunnerConfig {
    pub(crate) fn run(mut self, endpoint: &str) -> Result<()> {
        match self.control.take() {
            Some(control) => control.run(endpoint),
            None => runner(endpoint, self),
        }
    }
}

fn runner(endpoint: &str, config: RunnerConfig) -> Result<()> {
    let declaration = match config.declaration {
        Some(path) => {
            let bytes = bounded_input(std::fs::File::open(path)?, 4096)?;
            serde_json::from_slice::<Declaration>(&bytes)?
        }
        None => {
            let enabled_agents =
                (!config.enabled_agents.is_empty()).then_some(config.enabled_agents);
            Declaration::local_command().with_enabled_agents(enabled_agents)
        }
    };
    let slots = usize::from(declaration.total_slots());
    ensure!(
        serde_json::to_vec(&declaration)?.len() <= 4096,
        "runner declaration exceeds 4 KiB"
    );
    let config = config.command;
    config.validate()?;
    crate::supervisor::enable()?;
    let key = crate::api_key::read()?;
    let api = Api::new(endpoint)?;
    crate::supervisor::stop_descendants().context("runner capacity held pending local stop")?;
    let holds = until_acknowledged(api.get("/v1/runner/holds", &key))?;
    for id in serde_json::from_slice::<Vec<Uuid>>(&holds)? {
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
            run_assignment(&api, &key, &config, &assignment, None)?;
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
    let result = request(api.post("/v1/agent-launches", key, &registration))
        .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?));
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
    config: &CommandConfig,
    assignment: &Assignment,
    parent: Option<u32>,
) -> Result<()> {
    let Some((child, capture)) = (0..3).find_map(|attempt| {
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(200));
        }
        if parent.is_some_and(|pid| !crate::supervisor::has_parent(pid)) {
            return None;
        }
        match spawn_executor(api, config, assignment.run_id) {
            Ok(spawned) => Some(spawned),
            Err(error) => {
                eprintln!("executor spawn failed for {}: {error:#}", assignment.run_id);
                None
            }
        }
    }) else {
        return Ok(());
    };
    // A handoff can fail before stop is proved. Do not remove files that
    // could still be in use by an unconfirmed executor.
    let capture = capture.keep();
    if let Err(error) = handoff(child, api, key, assignment, &capture, parent) {
        eprintln!("executor handoff failed: {error}");
        if capture.exists() {
            eprintln!("usage capture retained at {}", capture.display());
        }
        // This reaper owns only this assignment. Clean up even if the
        // handoff failed before we could associate an execution nonce.
        crate::supervisor::stop_descendants().context("cleanup after ambiguous handoff")?;
        return Err(error);
    }
    Ok(())
}

pub(crate) const SUPERVISE_RUN: &str = "--supervise-local-run";

#[derive(Serialize, Deserialize)]
struct Supervision {
    parent: u32,
    runner_key: String,
    assignment: Assignment,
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

pub(crate) fn supervise_local_run(config: CommandConfig) -> Result<()> {
    config.validate()?;
    let work: Supervision =
        serde_json::from_slice(&bounded_input(std::io::stdin().lock(), 16 * 1024)?)?;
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
        &config,
        &work.assignment,
        Some(work.parent),
    )
}

fn spawn_supervisor(
    api: &Api,
    key: &str,
    config: &CommandConfig,
    assignment: Assignment,
) -> Result<Child> {
    let work = Supervision {
        parent: std::process::id(),
        runner_key: key.to_owned(),
        assignment,
    };
    let bytes = serde_json::to_vec(&work)?;
    let mut child = Command::new(std::env::current_exe()?)
        .env_clear()
        .env("PATH", crate::path())
        .env(SERVER_ENV, &api.endpoint)
        .arg(SUPERVISE_RUN)
        .args(&config.command)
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
    config: &CommandConfig,
    offers: Receiver<Availability>,
    slots: usize,
) -> Result<()> {
    let mut children: Vec<Child> = Vec::new();
    let mut closed = false;
    let mut lost = None;
    loop {
        let mut i = 0;
        while i < children.len() {
            match children[i].try_wait()? {
                Some(status) => {
                    children.swap_remove(i).wait()?;
                    if !status.success() {
                        lost = Some(anyhow::anyhow!(
                            "a per-run supervisor exited without a confirmed stop"
                        ));
                    }
                }
                None => i += 1,
            }
        }
        if lost.is_some() {
            let protected: Vec<_> = children.iter().map(Child::id).collect();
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
                match spawn_supervisor(api, key, config, assignment) {
                    Ok(child) => children.push(child),
                    Err(error) => lost = Some(error),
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
    loop {
        let response = api.post("/v1/work-availability", &key, declaration).send();
        match response {
            Ok(r) if r.status() == StatusCode::OK => match receive(r, &mut offer) {
                Ok(StreamEnd::Superseded) => return Ok(()),
                Ok(StreamEnd::Disconnected) => (),
                Err(_) => eprintln!("assignment stream interrupted"),
            },
            Ok(r) if r.status().is_client_error() => {
                bail!("runner connection rejected (HTTP {})", r.status().as_u16())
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

fn spawn_executor(
    api: &Api,
    config: &CommandConfig,
    run: Uuid,
) -> Result<(Child, tempfile::TempDir)> {
    let temp =
        std::path::absolute(std::env::temp_dir()).context("resolve runner temp directory")?;
    let capture = tempfile::Builder::new()
        .prefix(&format!("shunt-usage-{run}-"))
        .tempdir_in(temp)
        .context("create runner usage directory")?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .env("PATH", crate::path())
        .env(USAGE_PARENT, capture.path())
        .env(SERVER_ENV, &api.endpoint)
        .arg("execute");
    let child = command
        .arg("--")
        .args(&config.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start executor process")?;
    Ok((child, capture))
}

fn handoff(
    mut child: Child,
    api: &Api,
    runner_key: &str,
    assignment: &Assignment,
    capture: &Path,
    parent: Option<u32>,
) -> Result<()> {
    let mut input = child.stdin.take().context("open executor handoff")?;
    let sent = serde_json::to_writer(&mut input, assignment)
        .and_then(|()| input.flush().map_err(serde_json::Error::io));
    drop(input);
    let control = child.stdout.take().context("open executor control pipe")?;
    let mut message = String::new();
    BufReader::new(control).take(38).read_line(&mut message)?;
    let execution = message
        .strip_suffix('\n')
        .and_then(|value| Uuid::parse_str(value).ok());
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
    let status = if let Some(id) = execution {
        let mut next_renewal = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if parent.is_some_and(|pid| !crate::supervisor::has_parent(pid)) {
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
                    // Child still pins the numeric PID until it is reaped.
                    child.kill()?;
                    break child.wait()?;
                }
                next_renewal = Instant::now() + Duration::from_secs(20);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    } else {
        // No valid control message, so admission cannot be attributed to
        // this invocation. Never submit local evidence for a guessed owner.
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
    if let Some(id) = execution {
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
    // Handoff or executor failure is reportable but does not undo the
    // verified local cleanup and exact stop acknowledgment above.
    if let Err(error) = sent {
        eprintln!("executor did not receive the assignment: {error}");
    }
    if !status.success() {
        eprintln!("executor did not acknowledge completion");
    }
    Ok(())
}
