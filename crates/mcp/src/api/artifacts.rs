//! Explicit metadata allowlist; content is returned only by the dedicated read tool.
mod attach;
pub(crate) mod content;
use super::{Api, Method, Result, Value, ensure, json, parse, schema, tool};
pub(crate) use attach::large_frame_limit;
use serde::{Deserialize, Serialize};
use shunt_api::artifacts::{NamePage, Version, valid_artifact_name};

const LIST: &str = "list_issue_artifacts";
const SHOW: &str = "show_issue_artifact";
const HISTORY: &str = "list_issue_artifact_versions";

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, LIST | SHOW | HISTORY | attach::TOOL | content::TOOL)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    project: String,
    issue: String,
    after: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    project: String,
    issue: String,
    name: String,
    version: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    project: String,
    issue: String,
    name: String,
    before: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct VersionMetadataPage {
    name: String,
    current: Version,
    history: Vec<Version>,
    next_before: Option<i64>,
}

impl Api {
    pub(super) async fn artifact_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        match name {
            attach::TOOL => self.attach_inline(arguments).await,
            LIST => {
                let List {
                    project,
                    issue,
                    after,
                } = parse(arguments)?;
                ensure!(
                    after.as_deref().is_none_or(valid_artifact_name),
                    "invalid artifact name cursor"
                );
                let path = format!("{}/artifacts/names", self.issue(&project, &issue)?);
                let mut request = self.request(Method::GET, path);
                if let Some(after) = after {
                    request = request.query(&[("after", after)]);
                }
                self.send_projection::<NamePage>(request).await
            }
            SHOW => {
                let Show {
                    project,
                    issue,
                    name,
                    version,
                } = parse(arguments)?;
                ensure!(valid_artifact_name(&name), "invalid artifact name");
                ensure!(
                    version.is_none_or(|version| version > 0),
                    "expected a positive artifact version"
                );
                let path = format!("{}/artifacts", self.issue(&project, &issue)?);
                let mut request = self.request(Method::GET, path).query(&[("name", name)]);
                if let Some(version) = version {
                    request = request.query(&[("version", version)]);
                }
                self.send_projection::<Version>(request).await
            }
            HISTORY => {
                let History {
                    project,
                    issue,
                    name,
                    before,
                } = parse(arguments)?;
                ensure!(valid_artifact_name(&name), "invalid artifact name");
                ensure!(
                    before.is_none_or(|before| before > 0),
                    "expected a positive artifact version cursor"
                );
                let path = format!("{}/artifacts/versions", self.issue(&project, &issue)?);
                let mut request = self.request(Method::GET, path).query(&[("name", name)]);
                if let Some(before) = before {
                    request = request.query(&[("before", before)]);
                }
                self.send_projection::<VersionMetadataPage>(request).await
            }
            _ => anyhow::bail!("unknown artifact tool"),
        }
    }
}

pub(super) fn tools() -> [Value; 5] {
    let project =
        json!({"type":"string","description":"Project ID in this connection's instance."});
    let issue = json!({"type":"string","description":"Issue number as a string, or issue UUID."});
    let name = json!({"type":"string","description":"Exact, case-sensitive artifact name.","minLength":1,"maxLength":128});
    [
        attach::tool_definition(),
        content::tool_definition(),
        tool(
            LIST,
            "List attached artifact names and current version metadata. Requires a current route or read-artifacts in the project.",
            schema(
                json!({"project":project,"issue":issue,"after":{"type":"string","description":"Pass the preceding page's next_after unchanged.","minLength":1,"maxLength":128}}),
                &["project", "issue"],
            ),
            true,
        ),
        tool(
            SHOW,
            "Read only the metadata for the current or an exact numbered artifact version. Requires a current route or read-artifacts in the project. Does not download content.",
            schema(
                json!({"project":project,"issue":issue,"name":name,"version":{"type":"integer","minimum":1}}),
                &["project", "issue", "name"],
            ),
            true,
        ),
        tool(
            HISTORY,
            "List metadata for a named artifact's current and retained older versions, without folder manifests or file content. Requires a current route or read-artifacts in the project.",
            schema(
                json!({"project":project,"issue":issue,"name":name,"before":{"type":"integer","minimum":1,"description":"Pass the preceding page's next_before unchanged."}}),
                &["project", "issue", "name"],
            ),
            true,
        ),
    ]
}
