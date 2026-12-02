//! Subtract acknowledgements at the actual HTTP boundary. Every successful write
//! reaches the real server before its first response is discarded.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde_json::Value;

#[derive(Default)]
pub struct Traffic {
    pub assignments: Vec<Value>,
    pub writes: HashMap<String, Vec<Value>>,
    pub launches: usize,
}

pub struct Proxy {
    pub url: String,
    pub traffic: Arc<Mutex<Traffic>>,
    pub connected: mpsc::Receiver<()>,
    stop: mpsc::Sender<()>,
    acceptor: Option<thread::JoinHandle<()>>,
}

impl Proxy {
    pub fn start(upstream: String) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let state = traffic.clone();
        let (ready, connected) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        socket.set_nonblocking(true).unwrap();
        let acceptor = thread::spawn(move || {
            let client = Client::builder()
                .no_proxy()
                .timeout(Some(Duration::from_secs(15)))
                .build()
                .unwrap();
            while stopped.try_recv().is_err() {
                match socket.accept() {
                    Ok((stream, _)) => {
                        let (upstream, traffic, client, ready) = (
                            upstream.clone(),
                            state.clone(),
                            client.clone(),
                            ready.clone(),
                        );
                        thread::spawn(move || {
                            // Closing either end is an expected part of the test.
                            let _ = forward(stream, &upstream, &traffic, &client, &ready);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            traffic,
            connected,
            stop,
            acceptor: Some(acceptor),
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        self.acceptor.take().unwrap().join().unwrap();
    }
}

fn forward(
    mut stream: TcpStream,
    upstream: &str,
    traffic: &Mutex<Traffic>,
    client: &Client,
    ready: &mpsc::Sender<()>,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().context("HTTP method")?.parse()?;
    let path = parts.next().context("HTTP path")?.to_owned();
    let mut call = client.request(method, format!("{upstream}{path}"));
    let mut length = 0;
    loop {
        line.clear();
        ensure!(reader.read_line(&mut line)? > 0, "request interrupted");
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').context("HTTP header")?;
        match name.to_ascii_lowercase().as_str() {
            "authorization" | "content-type" => call = call.header(name, value.trim()),
            "content-length" => length = value.trim().parse()?,
            _ => (),
        }
    }
    ensure!(length <= 512 * 1024, "unexpected request size");
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let response = call.body(body.clone()).send()?;
    if path.starts_with("/v1/assignments?") {
        ensure!(
            response.status().is_success(),
            "upstream refused the stream"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n")?;
        let _ = ready.send(());
        for line in BufReader::new(response).lines() {
            let line = line?;
            if let Some(data) = line.strip_prefix("data:") {
                let drop_delivery = {
                    let mut t = traffic.lock().unwrap();
                    t.assignments.push(serde_json::from_str(data)?);
                    t.assignments.len() == 1
                };
                if drop_delivery {
                    stream.write_all(b"data: {")?;
                } else {
                    writeln!(stream, "{line}\n")?;
                }
                // Reconnect after this frame, including after a successfully delegated run.
                break;
            }
        }
        return Ok(());
    }
    let status = response.status();
    let reply = response.bytes()?;
    if status.is_success() {
        let operation = path.rsplit('/').next().unwrap();
        let mut t = traffic.lock().unwrap();
        if matches!(operation, "start" | "logs" | "finish") {
            let reports = t.writes.entry(operation.to_owned()).or_default();
            reports.push(serde_json::from_slice(&body)?);
            if reports.len() == 1 {
                return Ok(());
            }
        } else if operation == "launch" {
            t.launches += 1;
        }
    }
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
        reply.len()
    )?;
    stream.write_all(&reply)?;
    Ok(())
}
