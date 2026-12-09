//! The only path from an MCP tool to Shunt. Neither credentials nor the target
//! instance are taken from request headers or tool arguments.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, Response, Url};
use ring::digest::{Context as Digest, SHA256};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use shunt_api::comments::{CommentHistory, IntegrationCommentPage};
use shunt_api::issues::{
    AppendComment, CommentReceipt, IntegrationIssueView, IssueList, IssuePage, MAX_PAGE,
    validate_comment_body,
};
use shunt_api::projects::{ProjectPage, ProjectView};
use shunt_api::references::{explicit_project_id, positive_issue_number, valid_instance_id};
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
    explicit_project_id(project).is_ok()
}
fn valid_issue(issue: &str) -> bool {
    // Tool arguments accept only the bounded bare spelling, not the CLI's
    // qualified references or its additional UUID aliases.
    (issue.len() <= 19 && positive_issue_number(issue).is_some())
        || Uuid::parse_str(issue)
            .is_ok_and(|id| id.hyphenated().to_string().eq_ignore_ascii_case(issue))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListProjects {
    after: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowProject {
    project: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListIssueComments {
    project: String,
    issue: String,
    after: Option<i64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListCommentRevisions {
    project: String,
    issue: String,
    comment_version: i64,
    after: Option<i64>,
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
        ensure!(valid_instance_id(instance), "invalid instance ID");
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
    fn project(&self, project: &str) -> Result<String> {
        ensure!(
            valid_project(project),
            "expected a project ID within the configured instance"
        );
        Ok(format!("{}/{project}", self.root))
    }
    fn issues(&self, project: &str) -> Result<String> {
        Ok(format!("{}/issues", self.project(project)?))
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
            .query(&IssueList {
                limit: Some(1),
                ..Default::default()
            })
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
        match name {
            "list_projects" => {
                let ListProjects { after } = parse(arguments)?;
                ensure!(
                    after.as_deref().is_none_or(valid_project),
                    "invalid project cursor"
                );
                let request = self.request(Method::GET, self.root.clone());
                let request = match after {
                    Some(after) => request.query(&[("after", after)]),
                    None => request,
                };
                self.send::<ProjectPage>(request, false).await
            }
            "show_project" => {
                let ShowProject { project } = parse(arguments)?;
                let url = format!("{}/pickup", self.project(&project)?);
                self.send::<ProjectView>(self.request(Method::GET, url), false)
                    .await
            }
            "list_issue_comments" => {
                let ListIssueComments {
                    project,
                    issue,
                    after,
                } = parse(arguments)?;
                let url = format!("{}/comments", self.issue(&project, &issue)?);
                let request = self.paged_read(url, after)?;
                self.send::<IntegrationCommentPage>(request, false).await
            }
            "list_comment_revisions" => {
                let ListCommentRevisions {
                    project,
                    issue,
                    comment_version,
                    after,
                } = parse(arguments)?;
                ensure!(
                    comment_version > 0,
                    "expected a positive comment issue version"
                );
                let url = format!(
                    "{}/comments/{comment_version}/history",
                    self.issue(&project, &issue)?
                );
                let request = self.paged_read(url, after)?;
                self.send::<CommentHistory>(request, false).await
            }
            "list_issues" => {
                let List {
                    project,
                    limit,
                    cursor,
                } = parse(arguments)?;
                ensure!(
                    limit.is_none_or(|n| (1..=MAX_PAGE).contains(&usize::from(n))),
                    "limit must be 1 through 32"
                );
                ensure!(
                    cursor
                        .as_ref()
                        .is_none_or(|s| !s.is_empty() && s.len() <= 4096),
                    "invalid cursor"
                );
                let mut r = self.request(Method::GET, self.issues(&project)?);
                if limit.is_some() || cursor.is_some() {
                    r = r.query(&IssueList {
                        limit: limit.map(usize::from),
                        cursor,
                        ..Default::default()
                    });
                }
                self.send::<IssuePage>(r, false).await
            }
            "show_issue" => {
                let Show { project, issue } = parse(arguments)?;
                self.send::<IntegrationIssueView>(
                    self.request(Method::GET, self.issue(&project, &issue)?),
                    false,
                )
                .await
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
                    base_version > 0 && validate_comment_body(&body).is_ok(),
                    "expected a positive base version and a nonempty comment of at most 4096 UTF-8 bytes"
                );
                let request = self
                    .request(
                        Method::POST,
                        format!("{}/comments", self.issue(&project, &issue)?),
                    )
                    .json(&AppendComment {
                        body,
                        base_version: Some(base_version),
                        request_id,
                        blind: None,
                    });
                self.send::<CommentReceipt>(request, true).await
            }
            _ => bail!("unknown tool"),
        }
    }

    fn paged_read(&self, url: String, after: Option<i64>) -> Result<reqwest::RequestBuilder> {
        ensure!(
            after.is_none_or(|after| after >= 0),
            "invalid comment cursor"
        );
        let request = self.request(Method::GET, url);
        Ok(match after {
            Some(after) => request.query(&[("after", after)]),
            None => request,
        })
    }

    async fn send<R: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        write: bool,
    ) -> Result<Value> {
        // One qualified operation per tool; no lookup, redirects or retries with a newer base.
        let response = request.send().await.map_err(|_| {
            anyhow::anyhow!("Shunt is unavailable; use the original arguments to retry")
        })?;
        if response.status().as_u16() == 409 && write {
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
        bounded_json::<R>(response).await
    }
}
fn parse<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|_| anyhow::anyhow!("invalid tool arguments"))
}
async fn bounded_json<R: DeserializeOwned>(mut response: Response) -> Result<Value> {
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
    // Validate the current contract, but pass through the original object:
    // reserializing the DTO would discard fields from a newer Shunt server.
    ensure!(value.is_object(), "invalid Shunt response");
    R::deserialize(&value).map_err(|_| anyhow::anyhow!("invalid Shunt response"))?;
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
    let after_version = json!({"type":"integer","minimum":0,"description":"Continue with the previous page's next_after."});
    json!({"tools":[
        tool("list_projects","List granted projects in stable ID order; requires read-projects.",schema(json!({"after":{"type":"string","description":"Continue with the previous page's next_after project ID."}}),&[]),true),
        tool("show_project","Read a granted project's default workflow, pickup and archive settings; requires read-projects.",schema(json!({"project":project}),&["project"]),true),
        tool("list_issue_comments","List current comment bodies on an issue; requires read-issues.",schema(json!({"project":project,"issue":issue,"after":after_version}),&["project","issue"]),true),
        tool("list_comment_revisions","List retained versions of a comment, identified by its issue_version from list_issue_comments; requires read-issues.",schema(json!({"project":project,"issue":issue,"comment_version":{"type":"integer","minimum":1},"after":after_version}),&["project","issue","comment_version"]),true),
        tool("list_issues","List issues in a granted project.",schema(json!({"project":project,"limit":{"type":"integer","minimum":1,"maximum":32},"cursor":{"type":"string"}}),&["project"]),true),
        tool("show_issue","Read an issue in a granted project.",schema(json!({"project":project,"issue":issue}),&["project","issue"]),true),
        tool("append_issue_comment","Append a comment to an issue routed to this integration. Retry an uncertain result with the same request ID, version and body.",schema(json!({"project":project,"issue":issue,"base_version":{"type":"integer","minimum":1},"request_id":{"type":"string","format":"uuid"},"body":{"type":"string","minLength":1,"maxLength":4096}}),&["project","issue","base_version","request_id","body"]),false)
    ]})
}
