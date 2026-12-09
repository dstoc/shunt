//! One-shot queue snapshots. The adapter closes the feed at the first event.
use anyhow::{Result, bail, ensure};
use reqwest::{Response, header::CONTENT_TYPE};
use serde::Deserialize;
use serde_json::{Value, json};
use shunt_api::routed::{MAX_QUEUE_SNAPSHOT_BYTES, QualifiedActorIssue};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Opening {
    Snapshot { issues: Vec<QualifiedActorIssue> },
}

#[derive(Default)]
struct SnapshotReader {
    bytes: usize,
    line: Vec<u8>,
    data: Vec<u8>,
    skip_lf: bool,
    first_line: bool,
}

impl SnapshotReader {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<Value>> {
        for &byte in chunk {
            self.bytes += 1;
            ensure!(
                self.bytes <= MAX_QUEUE_SNAPSHOT_BYTES,
                "Shunt queue snapshot exceeds the size limit"
            );
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            self.skip_lf = byte == b'\r';
            let line = std::mem::take(&mut self.line);
            let line = if std::mem::replace(&mut self.first_line, false) {
                line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
            } else {
                &line
            };
            if line.is_empty() {
                if self.data.is_empty() {
                    continue;
                }
                self.data.pop(); // SSE removes the final appended line ending.
                let Opening::Snapshot { issues } = serde_json::from_slice(&self.data)
                    .map_err(|_| anyhow::anyhow!("invalid Shunt queue snapshot"))?;
                return Ok(Some(json!({"issues": issues})));
            }
            if let Some(field) = line.strip_prefix(b"data:") {
                self.data
                    .extend_from_slice(field.strip_prefix(b" ").unwrap_or(field));
                self.data.push(b'\n');
            } else if line == b"data" {
                self.data.push(b'\n');
            }
        }
        Ok(None)
    }
}

pub(super) async fn opening_snapshot(mut response: Response) -> Result<Value> {
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream")),
        "Shunt queue did not return an event stream"
    );
    let mut reader = SnapshotReader {
        first_line: true,
        ..Default::default()
    };
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("could not read Shunt queue stream"))?
    {
        if let Some(snapshot) = reader.push(&chunk)? {
            return Ok(snapshot);
        }
    }
    bail!("Shunt queue closed before returning a complete snapshot")
}
