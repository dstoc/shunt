//! Inject transport faults around writes to the real Shunt server.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde_json::Value;

#[derive(Default)]
pub struct Traffic {
    pub streams: usize,
    pub availability: Vec<Value>,
    pub registrations: Vec<Value>,
    pub runner_registrations: Vec<Value>,
    pub writes: HashMap<String, Vec<Value>>,
    pub launches: usize,
}

#[derive(Clone, Copy)]
pub enum RestartAt {
    Registration,
    Claim,
}

#[derive(Clone)]
pub struct Pending {
    pub run: String,
    latch: Arc<Latch>,
}

#[derive(Default)]
struct Latch {
    released: Mutex<bool>,
    wake: Condvar,
}

impl Pending {
    pub fn release(&self) {
        *self.latch.released.lock().unwrap() = true;
        self.latch.wake.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let (released, _) = self
            .latch
            .wake
            .wait_timeout_while(self.latch.released.lock().unwrap(), timeout, |released| {
                !*released
            })
            .unwrap();
        *released
    }
}

pub struct RestartControl {
    pub committed: mpsc::Receiver<Pending>,
    pub stop: mpsc::Receiver<Pending>,
}

struct Pause {
    reached: mpsc::Sender<Pending>,
    selected: Mutex<Option<Pending>>,
}

impl Pause {
    fn new(reached: mpsc::Sender<Pending>) -> Self {
        Self {
            reached,
            selected: Mutex::new(None),
        }
    }

    fn for_run(&self, run: String) -> Option<Pending> {
        let mut selected = self.selected.lock().unwrap();
        if let Some(pending) = selected.as_ref() {
            // All retries of the selected run share its latch, even if the
            // initial proxy worker or client timed out. A successor is distinct.
            return (pending.run == run).then(|| pending.clone());
        }
        let pending = Pending {
            run,
            latch: Arc::new(Latch::default()),
        };
        *selected = Some(pending.clone());
        let _ = self.reached.send(pending.clone());
        Some(pending)
    }
}

struct RestartGates {
    checkpoint: RestartAt,
    committed: Pause,
    stop: Pause,
}

enum Faults {
    Passthrough,
    LostResponses(Condvar),
    Restart(RestartGates),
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
        Self::with_faults(upstream, Faults::LostResponses(Condvar::new()))
    }

    pub fn passthrough(upstream: String) -> Self {
        Self::with_faults(upstream, Faults::Passthrough)
    }

    pub fn pause_for_restart(upstream: String, checkpoint: RestartAt) -> (Self, RestartControl) {
        let (entered, committed) = mpsc::channel();
        let (stopping, stop) = mpsc::channel();
        let proxy = Self::with_faults(
            upstream,
            Faults::Restart(RestartGates {
                checkpoint,
                committed: Pause::new(entered),
                stop: Pause::new(stopping),
            }),
        );
        (proxy, RestartControl { committed, stop })
    }

    fn with_faults(upstream: String, faults: Faults) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let state = traffic.clone();
        let faults = Arc::new(faults);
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
                        let faults = Arc::clone(&faults);
                        thread::spawn(move || {
                            // Closing either end is an expected part of the test.
                            let _ = forward(stream, &upstream, &traffic, &client, &ready, &faults);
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
    faults: &Faults,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method: reqwest::Method = parts.next().context("HTTP method")?.parse()?;
    let path = parts.next().context("HTTP path")?.to_owned();
    let mut call = client.request(method.clone(), format!("{upstream}{path}"));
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
    // Lose the stream after handing the job to the executor. Require the daemon
    // to reconnect and receive the frozen job before a first start can proceed.
    if let Faults::LostResponses(replayed) = faults
        && path.ends_with("/start")
    {
        let (state, _) = replayed
            .wait_timeout_while(traffic.lock().unwrap(), Duration::from_secs(10), |state| {
                state.streams < 3
            })
            .unwrap();
        ensure!(
            state.streams >= 3,
            "runner did not reconnect before first start"
        );
    }
    let operation = path.split('?').next().unwrap().rsplit('/').next().unwrap();
    if let Faults::Restart(gates) = faults
        && method == reqwest::Method::POST
        && operation == "ownership"
        && matches!(gates.checkpoint, RestartAt::Claim)
    {
        let report: Value = serde_json::from_slice(&body)?;
        if report["observation"] == "stopped" {
            let run = path.rsplit('/').nth(1).context("stop run ID")?;
            if let Some(pending) = gates.stop.for_run(run.into())
                && !pending.wait(super::WAIT)
            {
                // Closing a timed-out request is not permission to forward it.
                return Ok(());
            }
        }
    }
    let response = call.body(body.clone()).send()?;
    if path == "/v1/work-availability" {
        ensure!(
            response.status().is_success(),
            "upstream refused the stream"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n")?;
        let connection = {
            let mut state = traffic.lock().unwrap();
            state.streams += 1;
            state.streams
        };
        let _ = ready.send(());
        let Faults::LostResponses(replayed) = faults else {
            // Keep the real availability stream (including its generation) intact.
            std::io::copy(&mut BufReader::new(response), &mut stream)?;
            return Ok(());
        };
        replayed.notify_all();
        for line in BufReader::new(response).lines() {
            let line = line?;
            if let Some(data) = line.strip_prefix("data:") {
                match connection {
                    1 => {
                        traffic
                            .lock()
                            .unwrap()
                            .availability
                            .push(serde_json::from_str(data)?);
                        stream.write_all(b"data: {")?;
                        break;
                    }
                    2 => {
                        traffic
                            .lock()
                            .unwrap()
                            .availability
                            .push(serde_json::from_str(data)?);
                        writeln!(stream, "{line}\n")?;
                        // Retain this generation until registration has replayed.
                        let (state, _) = replayed
                            .wait_timeout_while(
                                traffic.lock().unwrap(),
                                Duration::from_secs(10),
                                |state| state.registrations.len() < 2,
                            )
                            .unwrap();
                        ensure!(
                            state.registrations.len() == 2,
                            "registration did not replay"
                        );
                        break;
                    }
                    // Keep the reconnected stream open without delivering a new
                    // launch opportunity for the same stalled fixture issue.
                    _ => {}
                }
            }
        }
        return Ok(());
    }
    let status = response.status();
    let reply = response.bytes()?;
    if status.is_success()
        && method == reqwest::Method::POST
        && let Faults::Restart(gates) = faults
    {
        let run = match (gates.checkpoint, operation) {
            (RestartAt::Registration, "agent-launches") => Some(
                serde_json::from_slice::<Value>(&reply)?["run_id"]
                    .as_str()
                    .context("registered run ID")?
                    .to_owned(),
            ),
            (RestartAt::Claim, "claims") => {
                Some(path.rsplit('/').nth(1).context("claim run ID")?.to_owned())
            }
            _ => None,
        };
        if let Some(run) = run
            && let Some(pending) = gates.committed.for_run(run)
        {
            let _ = pending.wait(super::WAIT);
            // Upstream has committed. Drop this reply and any exact retry's reply.
            return Ok(());
        }
    }
    if status.is_success()
        && let Faults::LostResponses(replayed) = faults
    {
        let mut t = traffic.lock().unwrap();
        if operation == "runners" {
            // Record only the public receipt, never the credential in the request.
            t.runner_registrations.push(serde_json::from_slice(&reply)?);
            if t.runner_registrations.len() == 1 {
                return Ok(());
            }
        }
        if operation == "agent-launches" {
            t.registrations.push(serde_json::from_slice(&reply)?);
            replayed.notify_all();
        }
        if matches!(
            operation,
            "agent-launches" | "start" | "claims" | "logs" | "finish" | "journal"
        ) {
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

#[test]
fn restart_pause_fences_retries_after_timeout_until_explicit_release() {
    let (reached, tester) = mpsc::channel();
    let gate = Pause::new(reached);
    let first = gate.for_run("original".into()).unwrap();
    let control = tester.try_recv().unwrap();
    assert!(!first.wait(Duration::ZERO));
    let retry = gate.for_run("original".into()).unwrap();
    assert!(!retry.wait(Duration::ZERO));
    assert!(tester.try_recv().is_err());
    assert!(gate.for_run("successor".into()).is_none());
    control.release();
    assert!(retry.wait(Duration::ZERO));
    assert!(
        gate.for_run("original".into())
            .unwrap()
            .wait(Duration::ZERO)
    );
}
