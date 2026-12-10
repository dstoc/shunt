use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, PipeWriter, Read, Write};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use shunt::{protocol::*, workspace::Workspace};
use uuid::Uuid;

use crate::client::{Api, proxy_environment, until_acknowledged};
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
    let launch: AgentInputs = serde_json::from_slice(&until_acknowledged(
        api.get(&format!("{route}/launch"), &key)
            .query(&[("execution_id", start.execution_id)]),
    )?)?;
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
        run_command(&config, &workspace, &launch, &harness_env)
    })();
    let (process, logs, usage) = execution.unwrap_or_else(|error| {
        (
            ProcessResult::LaunchFailed {
                error: error.to_string(),
                checkouts,
            },
            Vec::new(),
            None,
        )
    });
    let report = ExecutionReport {
        execution_id: start.execution_id,
        report: Finish { process, usage },
    };
    let finish = api.post(&format!("{route}/finish"), &key, &report);
    for chunk in logs {
        until_acknowledged(api.post(
            &format!("{route}/logs"),
            &key,
            &ExecutionReport {
                execution_id: start.execution_id,
                report: chunk,
            },
        ))?;
    }
    until_acknowledged(finish)?;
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
) -> Result<(ProcessResult, Vec<LogChunk>, Option<Value>)> {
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
    let (status, chunks) = std::thread::scope(|threads| -> Result<_> {
        let output = threads.spawn(|| capture(stdout, OutputStream::Stdout, &exited));
        let errors = threads.spawn(|| capture(stderr, OutputStream::Stderr, &exited));
        let sent = send_input(stdin, &input, &mut child);
        let status = child.wait();
        exited.store(true, Ordering::Release);
        let status = status?;
        sent?;
        let mut logs = Vec::new();
        for handle in [output, errors] {
            let mut chunk = handle
                .join()
                .map_err(|_| anyhow::anyhow!("command reader stopped"))??;
            if !chunk.text.is_empty() {
                chunk.sequence = logs.len() as u32 + 1;
                logs.push(chunk);
            }
        }
        Ok((status, logs))
    })?;
    let checkouts = workspace.checkouts.clone();
    let result = match status.code() {
        Some(code) => ProcessResult::Exited { code, checkouts },
        None => ProcessResult::Interrupted { checkouts },
    };
    Ok((result, chunks, read_usage(&usage_path)))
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

fn capture(mut reader: impl Read, stream: OutputStream, exited: &AtomicBool) -> Result<LogChunk> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        // Before exit, drain even after the log fills so the harness can keep writing.
        // After exit, keep the available prefix and at most one extra read to detect overflow.
        let final_drain = exited.load(Ordering::Acquire);
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min(LOG_LIMIT - bytes.len());
                bytes.extend_from_slice(&buffer[..keep]);
                truncated |= keep < n;
                if final_drain && truncated {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if final_drain {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    truncated |= text.len() > LOG_LIMIT;
    text.truncate(text.floor_char_boundary(LOG_LIMIT.min(text.len())));
    Ok(LogChunk {
        sequence: 0,
        stream,
        text,
        truncated,
    })
}
