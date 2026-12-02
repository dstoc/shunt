use std::io::{BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode, Url,
    blocking::{Client, RequestBuilder, Response},
    redirect::Policy,
};
use serde::Serialize;
use shunt::protocol::*;

use crate::executor::CommandConfig;

pub struct Api {
    client: Client,
    endpoint: String,
}

impl Api {
    pub fn new(endpoint: &str) -> Result<Self> {
        let url = Url::parse(endpoint)?;
        ensure!(
            url.scheme() == "http"
                && url.host_str().is_some_and(|h| h
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()))
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a loopback HTTP origin"
        );
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .timeout(None)
                .connect_timeout(Duration::from_secs(3))
                .build()?,
            endpoint: endpoint.trim_end_matches('/').to_owned(),
        })
    }

    pub fn get(&self, path: &str, key: &str) -> RequestBuilder {
        self.client
            .get(format!("{}{path}", self.endpoint))
            .bearer_auth(key)
    }

    pub fn post(&self, path: &str, key: &str, body: &impl Serialize) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.endpoint))
            .bearer_auth(key)
            .json(body)
    }
}

/// CLI calls have a finite retry budget so the caller can recover interactively.
pub fn request(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, Some(4))
}

/// The live executor owns this request until acknowledgement or permanent rejection.
/// Retrying a cloned, already encoded body keeps an ambiguous write replayable.
pub fn until_acknowledged(request: RequestBuilder) -> Result<Vec<u8>> {
    send(request, None)
}

fn send(request: RequestBuilder, limit: Option<usize>) -> Result<Vec<u8>> {
    let mut delay = Duration::from_millis(100);
    let request = request.timeout(Duration::from_secs(10));
    for attempt in 1.. {
        let response = request
            .try_clone()
            .context("request body cannot be replayed")?
            .send();
        match response {
            Ok(response) if response.status().is_success() => {
                if let Ok(body) = response.bytes() {
                    return Ok(body.to_vec());
                }
            }
            Ok(response) => {
                let status = response.status();
                if !status.is_server_error()
                    && status != StatusCode::REQUEST_TIMEOUT
                    && status != StatusCode::TOO_MANY_REQUESTS
                {
                    bail!("Shunt request rejected (HTTP {})", status.as_u16());
                }
            }
            Err(error) if error.is_builder() => bail!("invalid Shunt request"),
            Err(_) => (),
        }
        if limit == Some(attempt) {
            break;
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(2));
    }
    bail!("Shunt request did not receive a complete acknowledgement")
}

pub fn runner(endpoint: &str, config: CommandConfig) -> Result<()> {
    config.validate()?;
    crate::supervisor::enable()?;
    let key = crate::secret("SHUNT_RUNNER_KEY")?;
    let api = Api::new(endpoint)?;
    loop {
        crate::supervisor::stop_descendants().context("runner capacity held pending local stop")?;
        let response = api
            .get("/v1/assignments", &key)
            .query(&[
                ("model", FIXED_CHOICE.model),
                ("effort", FIXED_CHOICE.effort),
                ("slots", "1"),
            ])
            .send();
        match response {
            Ok(r) if r.status() == StatusCode::OK => {
                if receive(r, endpoint, &config).is_err() {
                    eprintln!("assignment stream interrupted");
                }
            }
            Ok(r) if r.status().is_client_error() => {
                bail!("runner connection rejected (HTTP {})", r.status().as_u16())
            }
            _ => (),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn receive(response: Response, endpoint: &str, config: &CommandConfig) -> Result<()> {
    let mut reader = BufReader::new(response);
    let mut line = String::new();
    let mut pending = None;
    loop {
        line.clear();
        let n = Read::by_ref(&mut reader).take(8193).read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        ensure!(
            n <= 8192 && line.ends_with('\n'),
            "incomplete assignment frame"
        );
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(data) = line.strip_prefix("data:") {
            ensure!(pending.is_none(), "unexpected multiline assignment");
            pending = Some(serde_json::from_str::<Assignment>(data.trim_start())?);
        } else if line.is_empty()
            && let Some(assignment) = pending.take()
        {
            ensure!(
                assignment.model == FIXED_CHOICE.model && assignment.effort == FIXED_CHOICE.effort,
                "unsupported assignment"
            );
            handoff(endpoint, &assignment, config)?;
        }
    }
}

fn handoff(endpoint: &str, assignment: &Assignment, config: &CommandConfig) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .env("PATH", crate::path())
        .args(["--server", endpoint, "executor"]);
    if let Some(file) = &config.usage_file {
        command.arg("--usage-file").arg(file);
    }
    let mut child = command
        .arg("--")
        .args(&config.command)
        .stdin(Stdio::piped())
        .spawn()
        .context("start executor process")?;
    let mut input = child.stdin.take().context("open executor handoff")?;
    let sent = serde_json::to_writer(&mut input, assignment)
        .and_then(|()| input.flush().map_err(serde_json::Error::io));
    drop(input);
    let status = child.wait()?;
    crate::supervisor::stop_descendants().context("runner capacity held pending local stop")?;
    sent?;
    ensure!(status.success(), "executor did not acknowledge completion");
    Ok(())
}
