//! A single-turn Codex stdio exchange. The local rehearsal owns the peer command.
use std::{collections::VecDeque, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::oneshot,
    time::timeout,
};

const FRAME_BYTES: usize = 32 * 1024;
const FRAME_COUNT: usize = 128;
const DEADLINE: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct RequestId(u32);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: RequestId,
    result: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorReply {
    id: RequestId,
    #[serde(rename = "error")]
    _error: RpcError,
}

#[derive(Deserialize)]
struct RpcError {
    #[serde(rename = "code")]
    _code: i64,
    #[serde(rename = "message")]
    _message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    method: String,
    params: Value,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Frame {
    Reply(Reply),
    Error(ErrorReply),
    Notification(Notification),
}

#[derive(Deserialize)]
struct Identity {
    id: String,
}

#[derive(Deserialize)]
struct OpenedThread {
    thread: Identity,
    model: String,
}

#[derive(Deserialize)]
struct TurnReply {
    turn: Identity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    model: String,
    supported_reasoning_efforts: Vec<Effort>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Effort {
    reasoning_effort: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    data: Vec<Model>,
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Completed,
    Failed,
    Interrupted,
}
pub enum Outcome {
    Unsupported,
    Terminal {
        status: Status,
        usage: Option<Value>,
        diagnostic: Option<String>,
    },
}

struct Session {
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    // read_until can be interrupted while waiting for the operator. Retain its prefix.
    partial: Vec<u8>,
    frames: usize,
    sequence: u32,
    pending: VecDeque<Notification>,
}

impl Session {
    async fn read(&mut self) -> Result<Option<Frame>> {
        let remaining = FRAME_BYTES + 1 - self.partial.len();
        let n = (&mut self.stdout)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.partial)
            .await?;
        if n == 0 && self.partial.is_empty() {
            return Ok(None);
        }
        ensure!(self.partial.len() <= FRAME_BYTES, "record too large");
        ensure!(self.partial.ends_with(b"\n"), "incomplete record");
        self.frames += 1;
        ensure!(self.frames <= FRAME_COUNT, "record budget exhausted");
        // Only replies and notifications are admitted. In particular method+id is a
        // server request, even if it also carries a result or uses an unrelated ID.
        let frame = serde_json::from_slice(&self.partial).context("unexpected peer frame")?;
        self.partial.clear();
        Ok(Some(frame))
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= FRAME_BYTES, "request too large");
        self.stdin
            .as_mut()
            .context("closed input")?
            .write_all(&bytes)
            .await?;
        Ok(())
    }

    async fn call<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
        collect_turn_events: bool,
    ) -> Result<T> {
        self.sequence += 1;
        let id = RequestId(self.sequence);
        self.send(json!({"method":method,"id":id,"params":params}))
            .await?;
        loop {
            match self.read().await?.context("peer disconnected")? {
                Frame::Reply(reply) => {
                    ensure!(reply.id == id, "wrong reply id");
                    return serde_json::from_value(reply.result).context("unexpected reply");
                }
                Frame::Error(reply) => {
                    ensure!(reply.id == id, "wrong reply id");
                    bail!("peer rejected request");
                }
                Frame::Notification(n) if collect_turn_events => self.pending.push_back(n),
                Frame::Notification(_) => (),
            }
        }
    }

    async fn notice(&mut self) -> Result<Notification> {
        if let Some(n) = self.pending.pop_front() {
            return Ok(n);
        }
        match self.read().await?.context("peer disconnected")? {
            Frame::Notification(n) => Ok(n),
            Frame::Reply(_) | Frame::Error(_) => bail!("unsolicited reply"),
        }
    }

    async fn turn(
        &mut self,
        model: &str,
        effort: &str,
        prompt: &str,
        mut interrupt: oneshot::Receiver<()>,
    ) -> Result<Outcome> {
        let _: Value = self
            .call(
                "initialize",
                json!({"clientInfo":{"name":"shunt_fixture","version":"1"}}),
                false,
            )
            .await?;
        self.send(json!({"method":"initialized","params":{}}))
            .await?;
        let catalog: Catalog = self.call("model/list", json!({}), false).await?;
        let supported = catalog.data.iter().any(|m| {
            m.model == model
                && m.supported_reasoning_efforts
                    .iter()
                    .any(|e| e.reasoning_effort == effort)
        });
        if !supported {
            ensure!(catalog.next_cursor.is_none(), "incomplete model catalog");
            return Ok(Outcome::Unsupported);
        }
        let opened: OpenedThread = self
            .call(
                "thread/start",
                json!({"model":model,"cwd":std::env::current_dir()?}),
                false,
            )
            .await?;
        ensure!(
            opened.model == model && !opened.thread.id.is_empty(),
            "unexpected thread"
        );
        let thread = opened.thread.id;
        let started: TurnReply = self
            .call(
                "turn/start",
                json!({"threadId":thread,"effort":effort,"input":[{"type":"text","text":prompt}]}),
                true,
            )
            .await?;
        let turn = started.turn.id;
        ensure!(!turn.is_empty(), "missing turn id");
        let mut usage = None;
        let mut interrupt_done = false;
        loop {
            tokio::select! {
                signal = &mut interrupt, if !interrupt_done => {
                    interrupt_done = true;
                    if signal.is_ok() {
                        let params = json!({"threadId": thread, "turnId": turn});
                        let _: Value = self.call("turn/interrupt", params, true).await?;
                    }
                }
                notice = self.notice() => {
                    let notice = notice?;
                    let params = notice.params;
                    if params["threadId"].as_str() != Some(&thread) {
                        continue;
                    }
                    match notice.method.as_str() {
                        "thread/tokenUsage/updated" if params["turnId"].as_str() == Some(&turn) => {
                            usage = normalize_usage(&opened.model, &params["tokenUsage"])?;
                        }
                        "turn/completed" if params["turn"]["id"].as_str() == Some(&turn) => {
                            let terminal = &params["turn"];
                            let status = serde_json::from_value(terminal["status"].clone())
                                .context("unknown terminal status")?;
                            let diagnostic = if status == Status::Failed {
                                terminal["error"]["message"].as_str().map(|s|
                                    s.chars().filter(|c| !c.is_control()).take(256).collect())
                            } else {
                                None
                            };
                            return Ok(Outcome::Terminal { status, usage, diagnostic });
                        }
                        _ => (),
                    }
                }
            }
        }
    }
}

fn normalize_usage(model: &str, raw: &Value) -> Result<Option<Value>> {
    if !raw.is_object() {
        return Ok(None);
    }
    let total = &raw["total"];
    let report = json!({"model":model,"scope":"thread-total","tokenUsage":raw,
        "input_tokens":total["inputTokens"].as_u64(),"output_tokens":total["outputTokens"].as_u64(),
        "cache_read_tokens":total["cachedInputTokens"].as_u64()});
    Ok((serde_json::to_vec(&report)?.len() <= shunt::protocol::USAGE_LIMIT).then_some(report))
}

pub async fn exchange(
    mut command: Command,
    model: &str,
    effort: &str,
    prompt: &str,
    interrupt: oneshot::Receiver<()>,
) -> Result<Outcome> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut session = Session {
        stdin: child.stdin.take(),
        stdout: BufReader::new(child.stdout.take().context("missing stdout")?),
        partial: Vec::new(),
        frames: 0,
        sequence: 0,
        pending: VecDeque::new(),
    };
    let result = timeout(DEADLINE, async {
        let outcome = session.turn(model, effort, prompt, interrupt).await?;
        session.stdin.take();
        while let Some(frame) = session.read().await? {
            ensure!(
                matches!(frame, Frame::Notification(_)),
                "reply after session"
            );
        }
        ensure!(child.wait().await?.success(), "peer exited unsuccessfully");
        Ok(outcome)
    })
    .await
    .context("session deadline")
    .and_then(|r| r);
    if result.is_err() {
        drop(session);
        child.start_kill()?;
        timeout(Duration::from_secs(2), child.wait())
            .await
            .context("peer reap deadline")??;
    }
    result
}
