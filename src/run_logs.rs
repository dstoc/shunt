use std::{
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use shunt::protocol::{LOG_LIMIT, LogChunk, OutputStream};
use uuid::Uuid;

pub(crate) const CONTENT_TYPE: &str = "application/x-ndjson";

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LogStatus {
    Active,
    Complete,
    Truncated,
    Missing,
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Frame {
    Chunk { chunk: LogChunk },
    End { sequence: u32, status: LogStatus },
    Heartbeat,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Read saved run output; use --follow to stream live logs.
    Logs {
        /// Run UUID from agent list/history or runner logs.
        run: Uuid,
        #[arg(long)]
        follow: bool,
        /// Resume after this log sequence (shown with --json).
        #[arg(long, default_value_t)]
        after: u32,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, json: bool) -> Result<()> {
        let Self::Logs {
            run,
            follow,
            mut after,
        } = self;
        let api = crate::client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let mut failures = 0;
        // JSON can expand each byte to a six-byte escape.
        const MAX_FRAME: u64 = 6 * LOG_LIMIT as u64 + 1024;
        loop {
            let response = api
                .get(
                    &format!("/v1/agents/{run}/logs?follow={follow}&after={after}"),
                    &key,
                )
                .send();
            let response = match response {
                Ok(response) => response,
                Err(err) if follow && failures < 4 => {
                    failures += 1;
                    std::thread::sleep(Duration::from_millis(250 * failures));
                    if err.is_builder() {
                        return Err(err.into());
                    }
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            if !response.status().is_success() {
                bail!(
                    "Shunt request rejected (HTTP {})",
                    response.status().as_u16()
                );
            }
            ensure!(
                response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    == Some(CONTENT_TYPE),
                "unexpected run log content type"
            );
            let mut reader = BufReader::new(response);
            let mut line = Vec::new();
            loop {
                line.clear();
                let read = reader.by_ref().take(MAX_FRAME).read_until(b'\n', &mut line);
                match read {
                    Ok(0) => break,
                    Ok(_) if line.last() != Some(&b'\n') && (line.len() as u64) < MAX_FRAME => {
                        break;
                    }
                    Ok(_) => ensure!(
                        line.last() == Some(&b'\n'),
                        "run log frame exceeds size limit"
                    ),
                    Err(err) if !follow => return Err(err).context("read run log stream"),
                    Err(_) => break,
                }
                let frame: Frame =
                    serde_json::from_slice(&line).context("invalid run log frame")?;
                match &frame {
                    Frame::Chunk { chunk } => {
                        ensure!(
                            after.checked_add(1) == Some(chunk.sequence),
                            "discontinuous run log stream"
                        );
                        if json {
                            write_line(&line)?;
                        } else {
                            write_chunk(chunk)?;
                        }
                        after = chunk.sequence;
                        failures = 0;
                    }
                    Frame::End { sequence, status } => {
                        ensure!(*sequence == after, "misaligned run log checkpoint");
                        if json {
                            write_line(&line)?;
                        } else {
                            match status {
                                LogStatus::Truncated => eprintln!("Shunt: run log was truncated"),
                                LogStatus::Missing => {
                                    eprintln!("Shunt: run finished without a log")
                                }
                                LogStatus::Unknown => {
                                    eprintln!("Shunt: log completeness is unknown")
                                }
                                LogStatus::Active | LogStatus::Complete => {}
                            }
                        }
                        return Ok(());
                    }
                    Frame::Heartbeat => {}
                }
            }
            ensure!(
                follow && failures < 4,
                "run log stream interrupted at sequence {after}"
            );
            failures += 1;
            std::thread::sleep(Duration::from_millis(250 * failures));
        }
    }
}

fn write_line(line: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(line)?;
    out.flush()
}

fn write_chunk(chunk: &LogChunk) -> io::Result<()> {
    match chunk.stream {
        OutputStream::Stdout => {
            write_output(io::stdout().lock(), io::stdout().is_terminal(), &chunk.text)
        }
        OutputStream::Stderr => {
            write_output(io::stderr().lock(), io::stderr().is_terminal(), &chunk.text)
        }
    }
}

fn write_output(mut out: impl Write, tty: bool, text: &str) -> io::Result<()> {
    if tty {
        for (offset, ch) in text.char_indices() {
            if (ch.is_control() && !matches!(ch, '\n' | '\t'))
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                write!(out, "{}", ch.escape_default())?;
            } else {
                out.write_all(&text.as_bytes()[offset..offset + ch.len_utf8()])?;
            }
        }
    } else {
        out.write_all(text.as_bytes())?;
    }
    out.flush()
}
