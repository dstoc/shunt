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

#[cfg(test)]
mod tests {
    use super::*;

    fn reader() -> SnapshotReader {
        SnapshotReader {
            first_line: true,
            ..Default::default()
        }
    }

    #[test]
    fn accepts_fragmented_sse_and_returns_only_the_complete_first_snapshot() {
        let bytes = b"\xef\xbb\xbf: keepalive\r\nid: opaque\r\ndata: {\"type\":\"snapshot\",\r\ndata: \"issues\":[]}\r\n\r\ndata: not-json\r\n\r\n";
        let mut parser = reader();
        let mut snapshot = None;
        for byte in bytes {
            snapshot = parser.push(&[*byte]).unwrap();
            if snapshot.is_some() {
                break;
            }
        }
        assert_eq!(snapshot.unwrap(), json!({"issues":[]}));
        assert_eq!(
            reader()
                .push(b"data:{\"type\":\"snapshot\",\"issues\":[]}\r\r")
                .unwrap(),
            Some(json!({"issues":[]}))
        );
    }

    #[test]
    fn refuses_malformed_or_oversized_first_frame_and_never_returns_partial_data() {
        for bytes in [
            &b"data: {\"type\":\"page\",\"events\":[]}\n\n"[..],
            b"data: {\"type\":\"snapshot\",\"issues\":[{}]}\n\n",
            b"data: {\"type\":\"snapshot\",\"issues\":[\n\n",
            b"data\n\n",
        ] {
            assert!(reader().push(bytes).is_err());
        }
        assert!(
            reader()
                .push(b"data: {\"type\":\"snapshot\",\"issues\":[]}\n")
                .unwrap()
                .is_none()
        );
        let mut parser = reader();
        assert!(
            parser
                .push(&vec![b'x'; MAX_QUEUE_SNAPSHOT_BYTES])
                .unwrap()
                .is_none()
        );
        assert!(parser.push(b"x").is_err());
    }

    #[tokio::test]
    async fn drops_an_open_upstream_response_after_one_snapshot() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::mpsc,
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let frame = "data: {\"type\":\"snapshot\",\"issues\":[]}\n\n";
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{frame}\r\n", frame.len()).unwrap();
            let mut byte = [0; 1];
            tx.send(socket.read(&mut byte).is_ok_and(|n| n == 0))
                .unwrap();
        });
        let api = super::super::Api::new(&origin, "work", "sk-she-for-test".into()).unwrap();
        let snapshot = api
            .call("list_routed_issues", json!({"project":"ops"}))
            .await
            .unwrap();
        assert_eq!(snapshot, json!({"issues":[]}));
        // Let the async HTTP driver's cancellation run before joining the server thread.
        let disconnected =
            tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(4)))
                .await
                .unwrap()
                .unwrap();
        assert!(disconnected, "one-shot tool left the SSE response open");
        server.join().unwrap();
    }
}
