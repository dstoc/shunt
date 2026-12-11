use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, PipeWriter, Read, Write};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use shunt::{protocol::*, workspace::Workspace};
use uuid::Uuid;

use crate::client::{Api, proxy_environment, until_acknowledged, until_acknowledged_run_launch};
use crate::store::agents::AgentInputs;

pub(crate) const USAGE_PARENT: &str = "SHUNT_EXECUTOR_USAGE_PARENT";
pub(crate) const WORKSPACE_PARENT: &str = "SHUNT_EXECUTOR_WORKSPACE_PARENT";

#[derive(clap::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandConfig {
    /// Trusted local command and arguments. The harness receives the launch JSON on stdin.
    #[arg(last = true, required = true, num_args = 1..)]
    pub command: Vec<OsString>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutorConfig {
    pub(crate) command: CommandConfig,
    pub(crate) wrapper: Option<Vec<OsString>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_parent: Option<std::path::PathBuf>,
}

impl ExecutorConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        self.command.validate()?;
        if let Some(wrapper) = &self.wrapper {
            ensure!(
                wrapper
                    .first()
                    .is_some_and(|path| Path::new(path).is_absolute()),
                "supply an absolute path to the executor wrapper"
            );
        }
        // Leave room in the 64 KiB supervisor envelope for the selected
        // assignment and runner identity. Count actual encoded argv bytes.
        ensure!(
            serde_json::to_vec(self)
                .map_err(|_| anyhow::anyhow!("cannot encode executor configuration"))?
                .len()
                <= 32 * 1024,
            "encoded executor configuration exceeds 32 KiB"
        );
        Ok(())
    }
}

/// Runner-to-executor stdin. Credentials belong only in the process environment.
#[derive(serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutorInput {
    pub(crate) run_id: Uuid,
    pub(crate) model: String,
    pub(crate) effort: String,
}

impl From<&Assignment> for ExecutorInput {
    fn from(assignment: &Assignment) -> Self {
        Self {
            run_id: assignment.run_id,
            model: assignment.model.clone(),
            effort: assignment.effort.clone(),
        }
    }
}

impl CommandConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.command
                .first()
                .is_some_and(|p| std::path::Path::new(p).is_absolute()),
            "supply an absolute path to the fixture command"
        );
        Ok(())
    }
}

pub fn execute(endpoint: &str, config: CommandConfig) -> Result<()> {
    config.validate()?;
    let key = crate::api_key::read()?;
    ensure!(
        crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Run),
        "SHUNT_API_KEY must be a run key for execute"
    );
    let assignment: ExecutorInput =
        serde_json::from_slice(&read_bounded(std::io::stdin().lock(), 8192)?)
            .map_err(|_| anyhow::anyhow!("invalid executor input"))?;
    let api = Api::new(endpoint)?;
    let route = format!("/v1/runs/{}", assignment.run_id);
    let start = Start {
        execution_id: Uuid::new_v4(),
    };
    // The runner owns this pipe. No harness inherits it. Announce the nonce
    // before admission so death during an ambiguous start can be reconciled.
    writeln!(std::io::stdout().lock(), "{}", start.execution_id)?;
    std::io::stdout().flush()?;
    until_acknowledged(api.post(&format!("{route}/start"), &key, &start))?;
    let (launch_bytes, stream_logs) = until_acknowledged_run_launch(
        api.get(&format!("{route}/launch"), &key)
            .query(&[("execution_id", start.execution_id)]),
    )?;
    let launch: AgentInputs = serde_json::from_slice(&launch_bytes)?;
    ensure!(
        launch.launch.model == assignment.model && launch.launch.effort == assignment.effort,
        "inconsistent frozen launch decision"
    );
    let harness_env = [
        ("SHUNT_SERVER", endpoint.to_owned()),
        (crate::api_key::ENV, key.clone()),
        ("SHUNT_AGENT_RUN", assignment.run_id.to_string()),
        ("SHUNT_AGENT_EXECUTION", start.execution_id.to_string()),
        (
            "SHUNT_AGENT_CLI",
            std::env::current_exe()?
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid executable path"))?,
        ),
    ];

    let mut checkouts = Vec::new();
    let execution = (|| -> Result<_> {
        let declarations = launch
            .launch
            .repositories
            .iter()
            .map(|repo| (&repo.repository, repo.checkout_dir.as_str()))
            .collect::<Vec<_>>();
        let parent = std::env::var_os(WORKSPACE_PARENT);
        let workspace = Workspace::prepare_in(&declarations, parent.as_deref().map(Path::new))?;
        checkouts.clone_from(&workspace.checkouts);
        let upload = LogUpload {
            api: &api,
            path: format!("{route}/logs"),
            key: &key,
            execution_id: start.execution_id,
            live: stream_logs,
        };
        run_command(&config, &workspace, &launch, &harness_env, &upload)
    })();
    let (process, log_status, usage) = execution.unwrap_or_else(|error| {
        (
            ProcessResult::LaunchFailed {
                error: error.to_string(),
                checkouts,
            },
            RunLogStatus::Truncated,
            None,
        )
    });
    let report = ExecutionReport {
        execution_id: start.execution_id,
        report: Finish {
            process,
            usage,
            log_status: stream_logs.then_some(log_status),
        },
    };
    until_acknowledged(api.post(&format!("{route}/finish"), &key, &report))?;
    Ok(())
}

fn read_bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "input exceeds limit");
    Ok(bytes)
}

fn run_command(
    config: &CommandConfig,
    workspace: &Workspace,
    launch: &AgentInputs,
    env: &[(&str, String)],
    upload: &LogUpload<'_>,
) -> Result<(ProcessResult, RunLogStatus, Option<Value>)> {
    // The daemon can remove its private parent directory after verified
    // stop, including when this executor cannot run its own cleanup.
    let capture_dir = match std::env::var_os(USAGE_PARENT) {
        Some(parent) => tempfile::tempdir_in(parent),
        None => tempfile::tempdir(),
    }
    .context("create usage capture directory")?;
    let usage_path = capture_dir.path().join("usage.json");
    let input = serde_json::to_vec(launch)?;
    let (stdin_reader, stdin) = io::pipe()?;
    let (stdout, stdout_writer) = std::io::pipe()?;
    let (stderr, stderr_writer) = std::io::pipe()?;
    #[cfg(unix)]
    {
        rustix::io::ioctl_fionbio(&stdin, true)?;
        rustix::io::ioctl_fionbio(&stdout, true)?;
        rustix::io::ioctl_fionbio(&stderr, true)?;
    }
    let mut child = Command::new(&config.command[0])
        .args(&config.command[1..])
        .current_dir(workspace.path())
        .env("PATH", crate::path())
        .env("SHUNT_USAGE_FILE", &usage_path)
        .envs(
            launch
                .context
                .env
                .iter()
                .map(|variable| (&variable.name, &variable.value)),
        )
        .envs(proxy_environment())
        .envs(env.iter().map(|(key, value)| (*key, value)))
        // The harness gets the resolved run key. Its Shunt CLI cannot accept
        // both that key and the file setting the executor may have used.
        .env_remove("SHUNT_API_KEY_FILE")
        .stdin(stdin_reader)
        .stdout(stdout_writer)
        .stderr(stderr_writer)
        .spawn()
        .context("start fixture command")?;
    let exited = AtomicBool::new(false);
    let (status, log_status) = std::thread::scope(|threads| -> Result<_> {
        let (sender, receiver) = sync_channel(128);
        let other_sender = sender.clone();
        let finished = &exited;
        let output = threads.spawn(move || capture(stdout, OutputStream::Stdout, finished, sender));
        let errors =
            threads.spawn(move || capture(stderr, OutputStream::Stderr, finished, other_sender));
        let uploader = threads.spawn(move || upload.send(receiver, finished));
        let sent = send_input(stdin, &input, &mut child);
        let status = child.wait();
        exited.store(true, Ordering::Release);
        let complete = output.join().unwrap_or(false)
            & errors.join().unwrap_or(false)
            & uploader.join().unwrap_or(false);
        sent?;
        Ok((
            status?,
            if complete {
                RunLogStatus::Complete
            } else {
                RunLogStatus::Truncated
            },
        ))
    })?;
    let checkouts = workspace.checkouts.clone();
    let result = match status.code() {
        Some(code) => ProcessResult::Exited { code, checkouts },
        None => ProcessResult::Interrupted { checkouts },
    };
    Ok((result, log_status, read_usage(&usage_path)))
}

fn read_usage(path: &Path) -> Option<Value> {
    use rustix::fs::{Mode, OFlags, open};

    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = File::from(open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = read_bounded(file, USAGE_LIMIT).ok()?;
    let report: Value = serde_json::from_slice(&bytes).ok()?;
    // The server bounds the serialized value, which can grow during parsing.
    (report.is_object() && serde_json::to_vec(&report).ok()?.len() <= USAGE_LIMIT).then_some(report)
}

// Drop the writer at EOF or when the direct harness can no longer consume input.
fn send_input(mut stdin: PipeWriter, mut input: &[u8], child: &mut Child) -> io::Result<()> {
    while !input.is_empty() {
        match stdin.write(input) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => input = &input[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if child.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) if e.kind() == ErrorKind::BrokenPipe => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

const FLUSH_SIZE: usize = 4096;
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const PIPE_POLL: Duration = Duration::from_millis(5);

struct LogUpload<'a> {
    api: &'a Api,
    path: String,
    key: &'a str,
    execution_id: Uuid,
    live: bool,
}

impl LogUpload<'_> {
    fn send(&self, incoming: Receiver<LogChunk>, exited: &AtomicBool) -> bool {
        if !self.live {
            return self.send_legacy(incoming);
        }
        let mut deadline = None;
        for (i, mut chunk) in incoming.into_iter().enumerate() {
            if i >= LOG_CHUNK_COUNT_LIMIT as usize {
                return false;
            }
            chunk.sequence = i as u32 + 1;
            let report = ExecutionReport {
                execution_id: self.execution_id,
                report: chunk,
            };
            let request = self
                .api
                .post(&self.path, self.key, &report)
                .timeout(Duration::from_secs(1));
            loop {
                if exited.load(Ordering::Acquire)
                    && Instant::now()
                        >= *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(5))
                {
                    return false;
                }
                let Some(attempt) = request.try_clone() else {
                    return false;
                };
                match attempt.send() {
                    Ok(response) if response.status().is_success() => break,
                    Ok(response)
                        if !response.status().is_server_error()
                            && response.status() != reqwest::StatusCode::REQUEST_TIMEOUT
                            && response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS =>
                    {
                        return false;
                    }
                    Err(error) if error.is_builder() => return false,
                    _ => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        }
        true
    }

    // Old servers only receive the legacy bounded pair after the harness
    // exits. In particular their strict finish JSON must not get log_status.
    fn send_legacy(&self, incoming: Receiver<LogChunk>) -> bool {
        let mut streams = [OutputStream::Stdout, OutputStream::Stderr].map(|stream| LogChunk {
            sequence: 0,
            stream,
            text: String::new(),
            truncated: false,
        });
        for chunk in incoming {
            let index = usize::from(chunk.stream == OutputStream::Stderr);
            streams[index].text.push_str(&chunk.text);
            streams[index].truncated |= chunk.truncated;
        }
        for (i, mut chunk) in streams
            .into_iter()
            .filter(|chunk| !chunk.text.is_empty())
            .enumerate()
        {
            chunk.sequence = i as u32 + 1;
            let report = ExecutionReport {
                execution_id: self.execution_id,
                report: chunk,
            };
            if until_acknowledged(self.api.post(&self.path, self.key, &report)).is_err() {
                return false;
            }
        }
        true
    }
}

/// Keep at most an incomplete UTF-8 suffix between nonfinal chunks. Invalid
/// complete sequences follow the old lossy output policy.
fn utf8_prefix(bytes: &[u8], flush_all: bool) -> usize {
    if flush_all {
        return bytes.len();
    }
    let mut start = 0;
    while let Err(error) = std::str::from_utf8(&bytes[start..]) {
        start += error.valid_up_to();
        match error.error_len() {
            Some(invalid) => start += invalid,
            None => return start,
        }
    }
    bytes.len()
}

struct LogBuffer {
    bytes: Vec<u8>,
    first_byte: Option<Instant>,
    remaining: usize,
    complete: bool,
}

impl LogBuffer {
    fn flush(&mut self, stream: OutputStream, sender: &SyncSender<LogChunk>, final_chunk: bool) {
        let end = utf8_prefix(&self.bytes, final_chunk);
        if end == 0 {
            // Wait for more bytes rather than repeatedly flushing an incomplete code point.
            self.first_byte = None;
            return;
        }
        let mut text = String::from_utf8_lossy(&self.bytes[..end]).into_owned();
        if text.len() > self.remaining {
            text.truncate(text.floor_char_boundary(self.remaining));
            self.complete = false;
        }
        self.remaining -= text.len();
        let chunk = LogChunk {
            sequence: 0,
            stream,
            text,
            truncated: !self.complete,
        };
        if !chunk.text.is_empty() && sender.try_send(chunk).is_err() {
            self.complete = false;
        }
        self.bytes.drain(..end);
        self.first_byte = (!self.bytes.is_empty()).then(Instant::now);
    }
}

fn capture(
    mut reader: impl Read,
    stream: OutputStream,
    exited: &AtomicBool,
    sender: SyncSender<LogChunk>,
) -> bool {
    let mut pending = LogBuffer {
        bytes: Vec::with_capacity(FLUSH_SIZE + 3),
        first_byte: None,
        remaining: LOG_LIMIT,
        complete: true,
    };
    let mut bytes = [0; FLUSH_SIZE];
    let mut final_reads = 0;
    loop {
        // A detached descendant may inherit the write end. After the direct
        // child exits, drain the buffered data but never wait for that writer.
        let final_drain = exited.load(Ordering::Acquire);
        if final_drain && final_reads >= 2 * LOG_LIMIT / FLUSH_SIZE {
            pending.complete = false;
            break;
        }
        let limit = (FLUSH_SIZE.saturating_sub(pending.bytes.len())).clamp(1, bytes.len());
        match reader.read(&mut bytes[..limit]) {
            Ok(0) => break,
            Ok(n) => {
                final_reads += usize::from(final_drain);
                if pending.complete && pending.remaining > 0 {
                    pending.first_byte.get_or_insert_with(Instant::now);
                    pending.bytes.extend_from_slice(&bytes[..n]);
                } else {
                    pending.complete = false;
                    if final_drain {
                        break;
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if final_drain {
                    break;
                }
                std::thread::sleep(PIPE_POLL);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                pending.complete = false;
                break;
            }
        }
        if pending.bytes.len() >= FLUSH_SIZE
            || pending
                .first_byte
                .is_some_and(|start| start.elapsed() >= FLUSH_INTERVAL)
        {
            pending.flush(stream, &sender, false);
        }
    }
    pending.flush(stream, &sender, true);
    if !pending.complete {
        let _ = sender.try_send(LogChunk {
            sequence: 0,
            stream,
            text: String::new(),
            truncated: true,
        });
    }
    pending.complete
}
