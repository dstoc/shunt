//! Bounded first-frame reader; dropping the response releases the stream slot.
use anyhow::{Result, bail, ensure};
use reqwest::{Response, header::CONTENT_TYPE};
use shunt_api::routed::MAX_QUEUE_SNAPSHOT_BYTES;
pub(super) struct Frame {
    pub(super) id: Option<String>,
    pub(super) data: Vec<u8>,
}
#[derive(Default)]
pub(super) struct Reader {
    bytes: usize,
    line: Vec<u8>,
    data: Vec<u8>,
    id: Option<String>,
    skip_lf: bool,
    first_line: bool,
}

impl Reader {
    pub(super) fn new() -> Self {
        Self {
            first_line: true,
            ..Default::default()
        }
    }
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Option<Frame>> {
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
            let line = if std::mem::take(&mut self.first_line) {
                line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
            } else {
                &line
            };
            if line.is_empty() {
                if self.data.is_empty() {
                    continue;
                }
                self.data.pop(); // SSE removes the final appended line ending.
                return Ok(Some(Frame {
                    id: self.id.take(),
                    data: std::mem::take(&mut self.data),
                }));
            }
            if let Some(field) = line.strip_prefix(b"data:") {
                self.data
                    .extend_from_slice(field.strip_prefix(b" ").unwrap_or(field));
                self.data.push(b'\n');
            } else if let Some(value) = line.strip_prefix(b"id:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                self.id = Some(std::str::from_utf8(value)?.to_owned());
            } else if line == b"data" {
                self.data.push(b'\n');
            }
        }
        Ok(None)
    }
}

pub(super) async fn first_frame(mut response: Response) -> Result<Frame> {
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream")),
        "Shunt queue did not return an event stream"
    );
    let mut reader = Reader::new();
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
