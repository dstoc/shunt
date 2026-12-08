//! The only path from an MCP tool to Shunt. Neither credentials nor the target
//! instance are taken from request headers or tool arguments.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, Response, Url};
use ring::digest::{Context as Digest, SHA256};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::IpAddr, time::Duration};
use uuid::Uuid;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
#[derive(Clone)]
pub(crate) struct Api {
    client: Client,
    root: String,
    key: String,
    binding: String,
}
pub(crate) fn valid_project(project: &str) -> bool {
    (1..=64).contains(&project.len())
        && project != "auto"
        && project
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}
fn valid_issue(issue: &str) -> bool {
    (issue.len() <= 19
        && issue.bytes().all(|b| b.is_ascii_digit())
        && issue.parse::<i64>().is_ok_and(|n| n > 0))
        || Uuid::parse_str(issue)
            .is_ok_and(|id| id.hyphenated().to_string().eq_ignore_ascii_case(issue))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    project: String,
    limit: Option<u8>,
    cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    project: String,
    issue: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comment {
    project: String,
    issue: String,
    base_version: i64,
    request_id: Uuid,
    body: String,
}
impl Api {
    pub(crate) fn new(origin: &str, instance: &str, key: String) -> Result<Self> {
        let url = Url::parse(origin).map_err(|_| anyhow::anyhow!("invalid Shunt origin"))?;
        ensure!(
            url.scheme() == "http"
                && url.host_str().is_some_and(|host| host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()))
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a numeric loopback Shunt HTTP origin"
        );
        ensure!(
            (1..=64).contains(&instance.len())
                && instance.as_bytes()[0].is_ascii_alphanumeric()
                && instance
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid instance ID"
        );
        ensure!(
            key.strip_prefix("sk-she-")
                .is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_graphic())),
            "an integration key is required"
        );
        let root = format!(
            "{}/instances/{instance}/v1/projects",
            url.origin().ascii_serialization()
        );
        let mut hash = Digest::new(&SHA256);
        hash.update(root.as_bytes());
        hash.update(&[0]);
        hash.update(key.as_bytes());
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(15))
                .build()?,
            root,
            key,
            binding: hex::encode(hash.finish().as_ref()),
        })
    }
    pub(crate) fn binding_id(&self) -> &str {
        &self.binding
    }
    fn issues(&self, project: &str) -> Result<String> {
        ensure!(
            valid_project(project),
            "expected a project ID within the configured instance"
        );
        Ok(format!("{}/{project}/issues", self.root))
    }
    fn issue(&self, project: &str, issue: &str) -> Result<String> {
        ensure!(
            valid_issue(issue),
            "expected a positive issue number or a UUID"
        );
        Ok(format!("{}/{issue}", self.issues(project)?))
    }
    fn request(&self, method: Method, url: String) -> reqwest::RequestBuilder {
        self.client.request(method, url).bearer_auth(&self.key)
    }
    pub(crate) async fn authorize_project(&self, project: &str) -> Result<bool> {
        let response = self
            .request(Method::GET, self.issues(project)?)
            .query(&[("limit", "1")])
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Shunt is unavailable"))?;
        match response.status().as_u16() {
            200 => Ok(true),
            401 | 403 | 404 => Ok(false),
            _ => bail!("Shunt authorization is unavailable"),
        }
    }
    pub(crate) async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let request = match name {
            "list_issues" => {
                let List {
                    project,
                    limit,
                    cursor,
                } = parse(arguments)?;
                ensure!(
                    limit.is_none_or(|n| (1..=32).contains(&n)),
                    "limit must be 1 through 32"
                );
                ensure!(
                    cursor
                        .as_ref()
                        .is_none_or(|s| !s.is_empty() && s.len() <= 4096),
                    "invalid cursor"
                );
                let mut r = self.request(Method::GET, self.issues(&project)?);
                if let Some(n) = limit {
                    r = r.query(&[("limit", n)]);
                }
                if let Some(c) = cursor {
                    r = r.query(&[("cursor", c)]);
                }
                r
            }
            "show_issue" => {
                let Show { project, issue } = parse(arguments)?;
                self.request(Method::GET, self.issue(&project, &issue)?)
            }
            "append_issue_comment" => {
                let Comment {
                    project,
                    issue,
                    base_version,
                    request_id,
                    body,
                } = parse(arguments)?;
                ensure!(
                    base_version > 0
                        && !body.contains('\0')
                        && !body.trim().is_empty()
                        && body.len() <= 4096,
                    "expected a positive base version and a nonempty comment of at most 4096 UTF-8 bytes"
                );
                self.request(
                    Method::POST,
                    format!("{}/comments", self.issue(&project, &issue)?),
                )
                .json(&json!({"body":body,"base_version":base_version,"request_id":request_id}))
            }
            _ => bail!("unknown tool"),
        };
        // One qualified operation per tool; no lookup, redirects or retries with a newer base.
        let response = request.send().await.map_err(|_| {
            anyhow::anyhow!("Shunt is unavailable; use the original arguments to retry")
        })?;
        if response.status().as_u16() == 409 && name == "append_issue_comment" {
            bail!(
                "Shunt rejected the write (HTTP 409). For an uncertain result, retry with the original request ID, base version and body. For a new write, inspect the current issue before choosing a new base version and request ID."
            );
        }
        if !response.status().is_success() {
            bail!(
                "Shunt rejected the request (HTTP {})",
                response.status().as_u16()
            );
        }
        bounded_json(response).await
    }
}
fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|_| anyhow::anyhow!("invalid tool arguments"))
}
async fn bounded_json(mut response: Response) -> Result<Value> {
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= MAX_RESPONSE_BYTES as u64),
        "Shunt response exceeds size limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("could not read Shunt response"))?
    {
        ensure!(
            chunk.len() <= MAX_RESPONSE_BYTES - bytes.len(),
            "Shunt response exceeds size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).context("invalid Shunt response")?;
    ensure!(value.is_object(), "invalid Shunt response");
    Ok(value)
}
fn schema(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
fn tool(name: &str, description: &str, input: Value, read_only: bool) -> Value {
    json!({"name":name,"description":description,"inputSchema":input,"annotations":{"readOnlyHint":read_only,"destructiveHint":!read_only,"idempotentHint":true,"openWorldHint":false}})
}
pub(crate) fn catalog() -> Value {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let issue = json!({"type":"string","description":"Issue number as a string, or issue UUID."});
    json!({"tools":[
        tool("list_issues","List issues in a granted project.",schema(json!({"project":project,"limit":{"type":"integer","minimum":1,"maximum":32},"cursor":{"type":"string"}}),&["project"]),true),
        tool("show_issue","Read an issue in a granted project.",schema(json!({"project":project,"issue":issue}),&["project","issue"]),true),
        tool("append_issue_comment","Append a comment to an issue routed to this integration. Retry an uncertain result with the same request ID, version and body.",schema(json!({"project":project,"issue":issue,"base_version":{"type":"integer","minimum":1},"request_id":{"type":"string","format":"uuid"},"body":{"type":"string","minLength":1,"maxLength":4096}}),&["project","issue","base_version","request_id","body"]),false)
    ]})
}
