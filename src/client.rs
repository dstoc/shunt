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

// Every caller supplies an idempotent operation with a stable request body.
// Include reading the complete acknowledgement in the retry boundary.
pub fn request(build: impl Fn() -> RequestBuilder) -> Result<Vec<u8>> {
    for attempt in 0..4 {
        let result = build().timeout(Duration::from_secs(10)).send();
        match result {
            Ok(response) if response.status().is_success() => {
                if let Ok(body) = response.bytes() {
                    return Ok(body.to_vec());
                }
            }
            Ok(response) if !response.status().is_server_error() => {
                bail!(
                    "Shunt request rejected (HTTP {})",
                    response.status().as_u16()
                );
            }
            _ => (),
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(100 << attempt));
        }
    }
    bail!("Shunt request did not receive a complete acknowledgement")
}

pub fn runner(endpoint: &str, config: CommandConfig) -> Result<()> {
    config.validate()?;
    let key = crate::secret("SHUNT_RUNNER_KEY")?;
    let api = Api::new(endpoint)?;
    loop {
        let response = api
            .get("/v1/assignments", &key)
            .query(&[("model", MODEL), ("effort", EFFORT), ("slots", "1")])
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
                assignment.model == MODEL && assignment.effort == EFFORT,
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
    sent?;
    ensure!(status.success(), "executor did not acknowledge completion");
    Ok(())
}
