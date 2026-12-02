use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use shunt::{protocol::*, workspace::Checkout};
use uuid::Uuid;

use crate::client::{Api, until_acknowledged};

#[derive(clap::Args)]
pub struct CommandConfig {
    /// Optional synthetic JSON report from the executor deployment.
    #[arg(long)]
    pub usage_file: Option<PathBuf>,
    /// Trusted local command and arguments. The harness receives the launch JSON on stdin.
    #[arg(last = true, required = true, num_args = 1..)]
    pub command: Vec<OsString>,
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
    let assignment: Assignment =
        serde_json::from_slice(&read_bounded(std::io::stdin().lock(), 8192)?)?;
    ensure!(
        assignment.model == FIXED_CHOICE.model && assignment.effort == FIXED_CHOICE.effort,
        "unsupported assignment"
    );
    let api = Api::new(endpoint)?;
    let route = format!("/v1/runs/{}", assignment.run_id);
    let key = &assignment.run_key;
    let start = Start {
        execution_id: Uuid::new_v4(),
    };
    // The runner owns this pipe. No harness inherits it. Announce the nonce
    // before admission so death during an ambiguous start can be reconciled.
    writeln!(std::io::stdout().lock(), "{}", start.execution_id)?;
    std::io::stdout().flush()?;
    until_acknowledged(api.post(&format!("{route}/start"), key, &start))?;
    let launch: Launch = serde_json::from_slice(&until_acknowledged(
        api.get(&format!("{route}/launch"), key),
    )?)?;
    ensure!(
        launch.model == assignment.model && launch.effort == assignment.effort,
        "inconsistent frozen launch decision"
    );

    let mut revision = None;
    let execution = (|| -> Result<_> {
        let checkout = Checkout::create(&launch.repository)?;
        revision = Some(checkout.revision.clone());
        run_command(&config, &checkout, &launch)
    })();
    let (process, logs) = execution.unwrap_or_else(|error| {
        (
            ProcessResult::LaunchFailed {
                error: error.to_string(),
                revision,
            },
            Vec::new(),
        )
    });
    // A malformed or unreadable optional fixture cannot suppress the process result.
    let usage = config.usage_file.as_ref().and_then(|file| {
        File::open(file)
            .ok()
            .and_then(|f| read_bounded(f, USAGE_LIMIT).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    });
    let report = Finish { process, usage };
    let finish = api.post(&format!("{route}/finish"), key, &report);
    for chunk in logs {
        until_acknowledged(api.post(&format!("{route}/logs"), key, &chunk))?;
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
    checkout: &Checkout,
    launch: &Launch,
) -> Result<(ProcessResult, Vec<LogChunk>)> {
    let mut command = Command::new(&config.command[0]);
    let mut child = command
        .args(&config.command[1..])
        .current_dir(checkout.path())
        .env_clear()
        .env("PATH", crate::path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start fixture command")?;
    let stdout = child.stdout.take().context("open command stdout")?;
    let stderr = child.stderr.take().context("open command stderr")?;
    let (status, chunks) = std::thread::scope(|threads| -> Result<_> {
        let output = threads.spawn(move || capture(stdout, OutputStream::Stdout));
        let errors = threads.spawn(move || capture(stderr, OutputStream::Stderr));
        let mut stdin = child.stdin.take().context("open command stdin")?;
        let input = serde_json::to_vec(launch)?;
        let sent = stdin.write_all(&input);
        drop(stdin);
        let status = child.wait()?;
        if let Err(e) = sent
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(e.into());
        }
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
    let revision = checkout.revision.clone();
    let result = match status.code() {
        Some(code) => ProcessResult::Exited { code, revision },
        None => ProcessResult::Interrupted { revision },
    };
    Ok((result, chunks))
}

fn capture(mut reader: impl Read, stream: OutputStream) -> Result<LogChunk> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(LOG_LIMIT as u64)
        .read_to_end(&mut bytes)?;
    let extra = std::io::copy(&mut reader, &mut std::io::sink())?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    let truncated = extra != 0 || text.len() > LOG_LIMIT;
    text.truncate(text.floor_char_boundary(LOG_LIMIT.min(text.len())));
    Ok(LogChunk {
        sequence: 0,
        stream,
        text,
        truncated,
    })
}
