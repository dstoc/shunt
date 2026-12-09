//! Bounded incremental reader for the first complete Shunt SSE frame.
use crate::routed::MAX_QUEUE_SNAPSHOT_BYTES;
use std::io;

pub struct Frame {
    pub id: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Default)]
pub struct Reader {
    bytes: usize,
    line: Vec<u8>,
    data: Vec<u8>,
    id: Option<String>,
    skip_lf: bool,
    seen_line: bool,
}

impl Reader {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, chunk: &[u8]) -> io::Result<Option<Frame>> {
        for &byte in chunk {
            self.bytes += 1;
            if self.bytes > MAX_QUEUE_SNAPSHOT_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Shunt queue snapshot exceeds the size limit",
                ));
            }
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            self.skip_lf = byte == b'\r';
            let line = std::mem::take(&mut self.line);
            let line = if !std::mem::replace(&mut self.seen_line, true) {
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
                self.id = Some(
                    std::str::from_utf8(value)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                        .to_owned(),
                );
            } else if line == b"data" {
                self.data.push(b'\n');
            }
        }
        Ok(None)
    }
}
