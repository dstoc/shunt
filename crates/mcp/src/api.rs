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
use shunt_api::references::{
    explicit_project_id, positive_issue_number, valid_id, valid_instance_id,
};
use shunt_api::routed::{MAX_REQUIREMENTS, PullRequestEvidence, TakeClaimAction};

pub(crate) mod artifacts;
pub(crate) mod config;
pub(crate) mod feed;
pub(crate) mod knowledge;
pub(crate) mod lifecycle;
pub(crate) mod relations;
mod routed;
pub(crate) mod runs;
mod sse;
pub(crate) mod triage;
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
    workflow_id: Option<Uuid>,
    state_id: Option<Uuid>,
    effective_status: Option<shunt_api::issues::IssueStatus>,
    #[serde(default)]
    include_duplicates: bool,
    #[serde(default)]
    include_terminal: bool,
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
struct Transition {
    project: String,
    issue: String,
    action: String,
    base_version: i64,
    workflow_revision: u32,
    #[serde(default)]
    evidence_versions: Vec<Uuid>,
}

// The action views also carry dynamically scoped gate and entry details.
// Validate the fields needed by the next transition without dropping the rest.
#[derive(Deserialize)]
struct RoutedActionView {
    #[serde(rename = "issue_id")]
    _issue_id: Uuid,
    #[serde(rename = "version")]
    _version: i64,
    #[serde(rename = "workflow_revision")]
    _workflow_revision: u32,
    #[serde(rename = "available_actions")]
    _available_actions: Vec<String>,
    #[serde(default, rename = "pull_requests")]
    _pull_requests: Vec<PullRequestEvidence>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comment {
    project: String,
    issue: String,
    base_version: Option<i64>,
    request_id: Uuid,
    body: String,
}
fn upstream_origin(origin: &str) -> Result<Url> {
    let invalid = || {
        anyhow::anyhow!("expected an HTTPS origin or numeric loopback HTTP origin in SHUNT_SERVER")
    };
    // URL parsing normalizes dot segments, missing slashes, some whitespace,
    // and empty userinfo. Check the supplied spelling before that can happen.
    let (scheme, authority) = origin.split_once("://").ok_or_else(invalid)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    ensure!(
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !authority.is_empty()
            && !authority.contains(['/', '\\', '@', '?', '#'])
            && !authority.ends_with(':')
            && !origin.chars().any(|c| c.is_control() || c.is_whitespace()),
        invalid()
    );
    let url = Url::parse(origin).map_err(|_| invalid())?;
    ensure!(url.host().is_some(), invalid());
    if url.scheme() == "http" {
        let host = if let Some(ipv6) = authority.strip_prefix('[') {
            ipv6.split_once(']').map(|(host, _)| host)
        } else {
            authority.split(':').next()
        };
        ensure!(
            host.is_some_and(|host| host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())),
            invalid()
        );
    }
    Ok(url)
}
impl Api {
    pub(crate) fn new(origin: &str, instance: &str, key: String) -> Result<Self> {
        let url = upstream_origin(origin)?;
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
    fn routed_issue(&self, project: &str, issue: &str) -> Result<String> {
        let prefix = self
            .root
            .strip_suffix("/projects")
            .expect("API projects root");
        let root = self.issue(project, issue)?;
        let scoped = root.strip_prefix(prefix).expect("qualified issue root");
        Ok(format!("{prefix}/integration{scoped}"))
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
    async fn server_info(&self, arguments: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct ServerInfo {
            version: String,
        }

        ensure!(
            arguments.as_object().is_some_and(|args| args.is_empty()),
            "invalid tool arguments"
        );
        let base = self
            .root
            .strip_suffix("/projects")
            .expect("API projects root");
        let response = self
            .request(Method::GET, format!("{base}/integration/server-info"))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Shunt is unavailable"))?;
        let server_version = if response.status() == reqwest::StatusCode::NOT_FOUND {
            None
        } else {
            ensure!(
                response.status().is_success(),
                "Shunt rejected the request (HTTP {})",
                response.status().as_u16()
            );
            let bytes = read_bounded(response, 1024).await?;
            let info: ServerInfo = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid Shunt version response"))?;
            ensure!(
                (1..=128).contains(&info.version.len())
                    && info.version.as_bytes()[0].is_ascii_digit()
                    && info
                        .version
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)),
                "invalid Shunt version response"
            );
            Some(info.version)
        };
        Ok(json!({
            "adapter_version": env!("CARGO_PKG_VERSION"),
            "server_version": server_version
        }))
    }
    pub(crate) async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        match name {
            "server_info" => self.server_info(arguments).await,
            "list_routed_issues" => {
                let ShowProject { project } = parse(arguments)?;
                let url = format!("{}/activity", self.project(&project)?);
                let response = self
                    .request(Method::GET, url)
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .header(shunt_api::routed::QUEUE_TITLES_HEADER, "true")
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("Shunt queue is unavailable"))?;
                ensure!(
                    response.status().is_success(),
                    "Shunt rejected the queue request (HTTP {})",
                    response.status().as_u16()
                );
                routed::opening_snapshot(response).await
            }
            "list_routed_issue_actions" => {
                let Show { project, issue } = parse(arguments)?;
                let url = format!("{}/workflow", self.routed_issue(&project, &issue)?);
                self.send::<RoutedActionView>(self.request(Method::GET, url), false)
                    .await
            }
            "take_routed_issue_action" => {
                let Transition {
                    project,
                    issue,
                    action,
                    base_version,
                    workflow_revision,
                    evidence_versions,
                } = parse(arguments)?;
                ensure!(valid_id(&action), "invalid workflow action ID");
                ensure!(
                    base_version > 0 && workflow_revision > 0,
                    "expected positive issue and workflow versions"
                );
                ensure!(
                    evidence_versions.len() <= MAX_REQUIREMENTS,
                    "too many evidence versions"
                );
                let url = format!(
                    "{}/transition/{action}",
                    self.routed_issue(&project, &issue)?
                );
                let response = self.request(Method::POST, url).json(&TakeClaimAction {
                    base_version, workflow_revision, evidence_versions,
                }).send().await.map_err(|_| anyhow::anyhow!("Shunt transition outcome is uncertain. Inspect the current issue before deciding whether to try again."))?;
                if response.status().as_u16() == 409 {
                    bail!(
                        "Shunt rejected the transition (HTTP 409). Inspect the current permitted actions and versions before making a new decision."
                    );
                }
                if response.status().is_server_error() {
                    bail!(
                        "Shunt returned HTTP {}. Inspect the current issue before deciding whether to try again.",
                        response.status().as_u16()
                    );
                }
                ensure!(
                    response.status().is_success(),
                    "Shunt rejected the transition (HTTP {})",
                    response.status().as_u16()
                );
                bounded_json::<RoutedActionView>(response).await.context(
                    "Shunt transition outcome is uncertain. Inspect the current issue before deciding whether to try again.",
                )
            }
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
                    workflow_id,
                    state_id,
                    effective_status,
                    include_duplicates,
                    include_terminal,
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
                let r = self
                    .request(Method::GET, self.issues(&project)?)
                    .query(&IssueList {
                        workflow: workflow_id.map(|id| id.to_string()),
                        state: state_id.map(|id| id.to_string()),
                        effective_status,
                        include_duplicates,
                        include_terminal,
                        limit: limit.map(usize::from),
                        cursor,
                        ..Default::default()
                    });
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
                    base_version.is_none_or(|version| version > 0)
                        && validate_comment_body(&body).is_ok(),
                    "expected a positive base version and a nonempty comment of at most 4096 UTF-8 bytes"
                );
                let request = self
                    .request(
                        Method::POST,
                        format!("{}/comments", self.issue(&project, &issue)?),
                    )
                    .json(&AppendComment {
                        body,
                        base_version,
                        request_id,
                        blind: None,
                    });
                self.send::<CommentReceipt>(request, true).await
            }
            _ if lifecycle::recognized(name) => self.lifecycle_call(name, arguments).await,
            _ if relations::recognized(name) => self.relation_call(name, arguments).await,
            _ if triage::recognized(name) => self.triage_call(name, arguments).await,
            _ if artifacts::recognized(name) => self.artifact_tool(name, arguments).await,
            _ if knowledge::recognized(name) => self.knowledge_call(name, arguments).await,
            _ if runs::recognized(name) => self.run_read(name, arguments).await,
            _ => self.config_call(name, arguments).await,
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
        bounded_json::<R>(Self::checked_response(request, write).await?).await
    }

    async fn send_projection<R: DeserializeOwned + serde::Serialize>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Value> {
        let value = read_json(Self::checked_response(request, false).await?).await?;
        let projection =
            R::deserialize(value).map_err(|_| anyhow::anyhow!("invalid Shunt response"))?;
        Ok(serde_json::to_value(projection)?)
    }

    async fn checked_response(request: reqwest::RequestBuilder, write: bool) -> Result<Response> {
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
        Ok(response)
    }
}
fn parse<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|_| anyhow::anyhow!("invalid tool arguments"))
}
async fn bounded_json<R: DeserializeOwned>(response: Response) -> Result<Value> {
    let value = read_json(response).await?;
    // Most tools preserve future response fields after validating the current contract.
    // The narrow run/usage projections instead serialize their allowlisted fields.
    R::deserialize(&value).map_err(|_| anyhow::anyhow!("invalid Shunt response"))?;
    Ok(value)
}
async fn read_json(response: Response) -> Result<Value> {
    let bytes = read_bounded(response, MAX_RESPONSE_BYTES).await?;
    let value: Value = serde_json::from_slice(&bytes).context("invalid Shunt response")?;
    ensure!(value.is_object(), "invalid Shunt response");
    Ok(value)
}

async fn read_bounded(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "Shunt response exceeds size limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("could not read Shunt response"))?
    {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "Shunt response exceeds size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
fn schema(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
pub(crate) fn uses_request_id(name: &str) -> bool {
    matches!(
        name,
        "create_issue"
            | "append_issue_comment"
            | "append_journal"
            | "replace_journal"
            | "attach_issue_artifact"
    )
}
fn request_id_schema() -> Value {
    json!({"type":"string","format":"uuid","description":"Optional request UUID. If omitted, one is generated and returned on tool error. To retry, supply the same UUID and original arguments."})
}
fn tool(name: &str, description: &str, input: Value, read_only: bool) -> Value {
    json!({"name":name,"description":description,"inputSchema":input,"annotations":{"readOnlyHint":read_only,"destructiveHint":!read_only,"idempotentHint":!uses_request_id(name),"openWorldHint":false}})
}
pub(crate) fn catalog() -> Value {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let issue = json!({"type":"string","description":"Issue number as a string, or issue UUID."});
    let after_version = json!({"type":"integer","minimum":0,"description":"Continue with the previous page's next_after."});
    let mut routed_transition = tool(
        "take_routed_issue_action",
        "Take a permitted action using the versions and evidence from list_routed_issue_actions. If the outcome is uncertain or the versions changed, inspect current state before deciding what to do.",
        schema(
            json!({"project":project,"issue":issue,"action":{"type":"string","description":"Action ID from available_actions."},"base_version":{"type":"integer","minimum":1,"description":"Observed issue version."},"workflow_revision":{"type":"integer","minimum":1,"description":"Observed workflow revision."},"evidence_versions":{"type":"array","maxItems":MAX_REQUIREMENTS,"items":{"type":"string","format":"uuid"},"description":"Exact evidence version UUIDs required for the selected action."}}),
            &[
                "project",
                "issue",
                "action",
                "base_version",
                "workflow_revision",
            ],
        ),
        false,
    );
    routed_transition["annotations"]["idempotentHint"] = json!(false);
    let mut catalog = json!({"tools":[
        tool("server_info","Report the live Shunt MCP adapter and upstream server versions. An older upstream without version reporting returns a null server_version.",schema(json!({}),&[]),true),
        tool("list_routed_issues","Read a complete snapshot with issue titles for the work currently routed to this integration in a granted project. This does not watch for changes.",schema(json!({"project":project}),&["project"]),true),
        tool("list_routed_issue_actions","Read permitted actions and current artifact gate and pull request evidence for an issue routed to this integration.",schema(json!({"project":project,"issue":issue}),&["project","issue"]),true),
        routed_transition,
        tool("list_projects","List granted projects in stable ID order; requires read-projects.",schema(json!({"after":{"type":"string","description":"Continue with the previous page's next_after project ID."}}),&[]),true),
        tool("show_project","Read a granted project's default workflow, pickup and archive settings; requires read-projects.",schema(json!({"project":project}),&["project"]),true),
        tool("list_issue_comments","List current comment bodies on a routed issue or with read-issues.",schema(json!({"project":project,"issue":issue,"after":after_version}),&["project","issue"]),true),
        tool("list_comment_revisions","List retained versions of a comment, identified by its issue_version from list_issue_comments; requires read-issues.",schema(json!({"project":project,"issue":issue,"comment_version":{"type":"integer","minimum":1},"after":after_version}),&["project","issue","comment_version"]),true),
        tool("list_issues","List project issues. Omit terminal and duplicate issues unless explicitly included. All filters intersect; continue even from an empty page if it has a cursor.",schema(json!({"project":project,"workflow_id":{"type":"string","format":"uuid"},"state_id":{"type":"string","format":"uuid"},"effective_status":{"type":"string","enum":["quarantined","terminal","backlog","claimed","blocked","parked","ready"]},"include_duplicates":{"type":"boolean"},"include_terminal":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":32},"cursor":{"type":"string"}}),&["project"]),true),
        tool("show_issue","Read a routed issue or use read-issues in a granted project.",schema(json!({"project":project,"issue":issue}),&["project","issue"]),true),
        tool("append_issue_comment","Append a comment to an issue in a project granted edit-issue or to an issue currently routed to this integration. Omit the version to append against the current issue. Retry an uncertain result with the same request ID, version and body.",schema(json!({"project":project,"issue":issue,"base_version":{"type":"integer","minimum":1},"request_id":request_id_schema(),"body":{"type":"string","minLength":1,"maxLength":4096}}),&["project","issue","body"]),false)
    ]});
    catalog["tools"].as_array_mut().unwrap().extend(
        config::tools()
            .into_iter()
            .chain(runs::tools())
            .chain(artifacts::tools())
            .chain(knowledge::tools())
            .chain(triage::tools())
            .chain(relations::tools())
            .chain(lifecycle::tools()),
    );
    catalog
}

#[cfg(test)]
mod origin_tests {
    use super::upstream_origin;

    #[test]
    fn upstream_origin_accepts_https_and_numeric_loopback_http() {
        for (input, expected) in [
            (
                "https://shunt.example.ts.net",
                "https://shunt.example.ts.net",
            ),
            ("HTTPS://shunt.example:443/", "https://shunt.example"),
            ("https://[::1]:8443", "https://[::1]:8443"),
            ("http://127.0.0.2:3000/", "http://127.0.0.2:3000"),
            ("http://[::1]:3000", "http://[::1]:3000"),
        ] {
            assert_eq!(
                upstream_origin(input)
                    .unwrap()
                    .origin()
                    .ascii_serialization(),
                expected
            );
        }
    }

    #[test]
    fn upstream_origin_rejects_non_origins_and_non_loopback_http() {
        for input in [
            "http://shunt.example.ts.net",
            "http://100.64.0.2:3000",
            "http://localhost",
            "http://127.1",
            "https://agent:secret@shunt.example",
            "https://@shunt.example",
            "https://shunt.example/path",
            "https://shunt.example/.",
            "https://shunt.example/%2e",
            "https://shunt.example?",
            "https://shunt.example#",
            "https:shunt.example",
            "https:///shunt.example",
            "https://shunt.example:",
            "https://shunt.example:65536",
            "https://shunt.example\\/",
            "https://shunt.example\n",
            "ftp://shunt.example",
        ] {
            assert!(upstream_origin(input).is_err(), "accepted {input:?}");
        }
    }
}
