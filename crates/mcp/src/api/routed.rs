//! One-shot queue snapshots. The adapter closes the feed at the first event.
use anyhow::Result;
use reqwest::Response;
use serde_json::Value;
use shunt_api::routed::QueueOpening;

pub(super) async fn opening_snapshot(response: Response) -> Result<Value> {
    snapshot(&super::sse::first_frame(response).await?.data)
}
fn snapshot(bytes: &[u8]) -> Result<Value> {
    let QueueOpening::Snapshot(queue) = serde_json::from_slice(bytes)?;
    Ok(serde_json::to_value(queue)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use shunt_api::routed::MAX_QUEUE_SNAPSHOT_BYTES;
    #[derive(Default)]
    struct SnapshotReader(super::super::sse::Reader);
    impl SnapshotReader {
        fn push(&mut self, bytes: &[u8]) -> Result<Option<Value>> {
            self.0.push(bytes)?.map(|f| snapshot(&f.data)).transpose()
        }
    }
    fn reader() -> SnapshotReader {
        SnapshotReader(super::super::sse::Reader::new())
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
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(request.starts_with("get /instances/work/v1/projects/ops/activity "));
            assert!(request.contains("\r\nx-shunt-queue-titles: true\r\n"));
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
