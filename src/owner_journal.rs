use std::{
    fs::File,
    io::{self, IsTerminal, Read},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use reqwest::Method;
use shunt::context::{JOURNAL_BODY_LIMIT, JOURNAL_ENTRY_LIMIT};
pub(crate) use shunt_api::journals::{Append, Rewrite};
use uuid::Uuid;

use crate::{
    client,
    issue_reference::{project_path, selected_project},
    print_json,
};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Read the live journal or an exact retained version.
    Show {
        /// Workflow state UUID.
        #[arg(long, required = crate::api_key::Kind::from_env() != Some(crate::api_key::Kind::Run))]
        state: Option<Uuid>,
        /// Exact journal version to read.
        #[arg(long)]
        version: Option<i64>,
    },
    /// List version metadata without journal text.
    History {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Continuation cursor from journal history.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Append a UTF-8 entry and record a new version.
    Append {
        /// Workflow state UUID (inferred for an admitted run).
        #[arg(long, required = crate::api_key::Kind::from_env() != Some(crate::api_key::Kind::Run))]
        state: Option<Uuid>,
        /// Reuse this ID to retry the same write.
        #[arg(long, default_value_t = Uuid::new_v4(), hide_default_value = true)]
        request_id: Uuid,
        /// UTF-8 entry text; use "-" to read from stdin.
        #[arg(long)]
        body: String,
    },
    /// Replace the live journal body at an observed version.
    Rewrite {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Reuse this ID to retry the same write.
        #[arg(long, default_value_t = Uuid::new_v4(), hide_default_value = true)]
        request_id: Uuid,
        /// Current version from journal show.
        #[arg(long)]
        base_version: i64,
        /// UTF-8 file containing the replacement journal.
        #[arg(long)]
        file: PathBuf,
    },
}

fn path(reference: &str, state: Uuid) -> Result<String> {
    project_path(reference, |project| {
        format!("/v1/projects/{project}/states/{state}/journal")
    })
}

fn read_text(file: PathBuf, limit: usize) -> Result<String> {
    let mut text = String::new();
    File::open(file)?
        .take(limit as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= limit, "journal input exceeds {limit} bytes");
    Ok(text)
}

fn read_append_body(body: String) -> Result<String> {
    if body != "-" {
        ensure!(
            body.len() <= JOURNAL_ENTRY_LIMIT,
            "journal input exceeds {JOURNAL_ENTRY_LIMIT} bytes"
        );
        return Ok(body);
    }

    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "--body - requires a pipe or input redirection"
    );
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take((JOURNAL_ENTRY_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .context("could not read journal entry from stdin")?;
    ensure!(
        bytes.len() <= JOURNAL_ENTRY_LIMIT,
        "journal input exceeds {JOURNAL_ENTRY_LIMIT} bytes"
    );
    String::from_utf8(bytes).context("journal stdin must be valid UTF-8")
}

impl Command {
    pub fn run(self, server: &str, project: Option<&str>, explicit_instance: bool) -> Result<()> {
        use crate::api_key::Kind;

        let key = crate::api_key::read()?;
        let api = client::Api::new(server)?;
        if Kind::of(&key) == Some(Kind::Run) {
            let (run, execution) = crate::agent_ids()?;
            let path = format!("/v1/agents/{run}/journal");
            let request = match self {
                Self::Show { state, version } => {
                    ensure!(
                        project.is_none()
                            && !explicit_instance
                            && state.is_none()
                            && version.is_none(),
                        "run journal show does not accept --project, --instance, --state, or --version"
                    );
                    api.get(&path, &key).query(&[("execution_id", execution)])
                }
                Self::Append {
                    state,
                    request_id,
                    body,
                } => {
                    ensure!(
                        project.is_none() && !explicit_instance && state.is_none(),
                        "run journal append does not accept --project, --instance, or --state"
                    );
                    api.post(
                        &path,
                        &key,
                        &serde_json::json!({
                            "execution_id": execution,
                            "request_id": request_id,
                            "entry": read_append_body(body)?,
                        }),
                    )
                }
                _ => anyhow::bail!("only journal show and append are available to a run"),
            };
            return print_json(&client::request_bounded(request, 512 * 1024)?);
        }
        ensure!(
            Kind::of(&key) != Some(Kind::Runner),
            "the runner daemon key cannot access journals"
        );
        let project = selected_project(project)?;
        let request = match self {
            Self::Show { state, version } => {
                let state = state.context("journal show requires --state")?;
                let request = api.get(&path(&project, state)?, &key);
                match version {
                    Some(version) => request.query(&[("version", version)]),
                    None => request,
                }
            }
            Self::History { state, cursor } => {
                let request = api.get(&format!("{}/versions", path(&project, state)?), &key);
                match cursor {
                    Some(cursor) => request.query(&[("cursor", cursor)]),
                    None => request,
                }
            }
            Self::Append {
                state,
                request_id,
                body,
            } => api.post(
                &path(&project, state.context("journal append requires --state")?)?,
                &key,
                &Append {
                    request_id,
                    entry: read_append_body(body)?,
                },
            ),
            Self::Rewrite {
                state,
                request_id,
                base_version,
                file,
            } => api
                .request(Method::PUT, &path(&project, state)?, &key)
                .json(&Rewrite {
                    request_id,
                    base_version,
                    body: read_text(file, JOURNAL_BODY_LIMIT)?,
                }),
        };
        print_json(&client::request_bounded(request, 512 * 1024)?)
    }
}
