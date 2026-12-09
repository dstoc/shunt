//! A single qualified source read. Cursors are private to the adapter.
use super::{Api, sse};
use anyhow::{Result, bail, ensure};
use reqwest::{Method, header::ACCEPT};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const PAGE_LIMIT: usize = 64;
pub(crate) enum Read {
    Frame {
        cursor: String,
        events: Vec<Occurrence>,
    },
    Denied,
    Reset,
    Idle,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Occurrence {
    Routed(Uuid),
    Changed { issue: Uuid, kind: ChangeKind },
}
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeKind {
    Created,
    Updated,
}
impl ChangeKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Source {
    Snapshot {
        issues: Vec<shunt_api::routed::QualifiedActorIssue>,
    },
    Page {
        events: Vec<Change>,
    },
}
#[derive(Deserialize)]
struct Change {
    membership: Membership,
    issue_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Membership {
    Entered,
    Updated,
    Exited,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChangesSource {
    Opened,
    Change { event: IssueChange },
}
#[derive(Deserialize)]
struct IssueChange {
    issue_id: Uuid,
    kind: ChangeKind,
}

enum SourceRead {
    Frame(sse::Frame),
    Interrupted(Read),
}

impl Api {
    pub(crate) async fn routed_frame(&self, project: &str, cursor: Option<&str>) -> Result<Read> {
        let url = format!("{}/activity", self.project(project)?);
        let frame = match self.source_frame(url, cursor).await? {
            SourceRead::Frame(frame) => frame,
            SourceRead::Interrupted(read) => return Ok(read),
        };
        let id = checkpoint(frame.id)?;
        let events = match (cursor, serde_json::from_slice::<Source>(&frame.data)?) {
            (None, Source::Snapshot { issues }) => {
                drop(issues);
                Vec::new()
            }
            (Some(_), Source::Page { events }) => {
                ensure!(events.len() <= PAGE_LIMIT, "oversized Shunt page");
                events
                    .into_iter()
                    .filter(|e| matches!(e.membership, Membership::Entered))
                    .map(|e| Occurrence::Routed(e.issue_id))
                    .collect()
            }
            _ => bail!("unexpected Shunt source frame"),
        };
        Ok(Read::Frame { cursor: id, events })
    }
    pub(crate) async fn changes_frame(
        &self,
        project: &str,
        issue: Uuid,
        cursor: Option<&str>,
    ) -> Result<Read> {
        let url = format!("{}/changes", self.issue(project, &issue.to_string())?);
        let frame = match self.source_frame(url, cursor).await? {
            SourceRead::Frame(frame) => frame,
            SourceRead::Interrupted(read) => return Ok(read),
        };
        let id = checkpoint(frame.id)?;
        let events = match (
            cursor,
            serde_json::from_slice::<ChangesSource>(&frame.data)?,
        ) {
            (None, ChangesSource::Opened) => vec![],
            (Some(_), ChangesSource::Change { event }) if event.issue_id == issue => {
                vec![Occurrence::Changed {
                    issue,
                    kind: event.kind,
                }]
            }
            _ => bail!("unexpected Shunt issue change frame"),
        };
        Ok(Read::Frame { cursor: id, events })
    }
    async fn source_frame(&self, url: String, cursor: Option<&str>) -> Result<SourceRead> {
        let mut request = self
            .request(Method::GET, url)
            .header(ACCEPT, "text/event-stream");
        if let Some(cursor) = cursor {
            request = request.header("last-event-id", cursor);
        }
        let response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Shunt feed unavailable"))?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 | 404 => return Ok(SourceRead::Interrupted(Read::Denied)),
            422 if cursor.is_some() => return Ok(SourceRead::Interrupted(Read::Reset)),
            _ => bail!("Shunt rejected the source read"),
        }
        let read = sse::first_frame(response);
        let frame = if cursor.is_some() {
            // The resumed stream can stay idle forever. Yield to other subscriptions.
            match tokio::time::timeout(Duration::from_secs(2), read).await {
                Ok(r) => r?,
                Err(_) => return Ok(SourceRead::Interrupted(Read::Idle)),
            }
        } else {
            read.await?
        };
        Ok(SourceRead::Frame(frame))
    }
    pub(crate) async fn still_routed(&self, project: &str, id: Uuid) -> Result<bool> {
        // The integration issue stream proves current route membership without
        // running artifact/evidence preflight or requiring read-issues.
        let url = format!("{}/activity", self.issue(project, &id.to_string())?);
        let res = self
            .request(Method::GET, url)
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Shunt unavailable"))?;
        match res.status().as_u16() {
            200 => {
                // Shunt rechecks authority before emitting this frame. A bare
                // HTTP 200 (e.g. authorization lost during setup) is not proof.
                let frame = sse::first_frame(res).await?;
                checkpoint(frame.id)?;
                let IssueSource::Snapshot { issue } = serde_json::from_slice(&frame.data)?;
                ensure!(issue.issue_id == id, "unexpected Shunt issue snapshot");
                Ok(true)
            }
            401 | 403 | 404 => Ok(false),
            _ => bail!("Shunt route check unavailable"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IssueSource {
    Snapshot {
        issue: shunt_api::routed::QualifiedActorIssue,
    },
}

fn checkpoint(id: Option<String>) -> Result<String> {
    id.filter(|id| {
        !id.is_empty()
            && id.len() <= 512
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    })
    .ok_or_else(|| anyhow::anyhow!("invalid Shunt checkpoint"))
}
