//! A single qualified source read. Cursors are private to the adapter.
use super::{Api, sse};
use anyhow::{Result, bail, ensure};
use reqwest::{Method, header::ACCEPT};
use serde::Deserialize;
use std::time::Duration;
use uuid::Uuid;

pub(crate) const PAGE_LIMIT: usize = 64;
pub(crate) enum Read {
    Frame { cursor: String, entered: Vec<Uuid> },
    Denied,
    Reset,
    Idle,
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
impl Api {
    pub(crate) async fn routed_frame(&self, project: &str, cursor: Option<&str>) -> Result<Read> {
        let url = format!("{}/activity", self.project(project)?);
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
            401 | 403 | 404 => return Ok(Read::Denied),
            422 if cursor.is_some() => return Ok(Read::Reset),
            _ => bail!("Shunt rejected the source read"),
        }
        let read = sse::first_frame(response);
        let frame = if cursor.is_some() {
            // The resumed stream can stay idle forever. Yield to other subscriptions.
            match tokio::time::timeout(Duration::from_secs(2), read).await {
                Ok(r) => r?,
                Err(_) => return Ok(Read::Idle),
            }
        } else {
            read.await?
        };
        let id = frame
            .id
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 512
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            })
            .ok_or_else(|| anyhow::anyhow!("invalid Shunt checkpoint"))?;
        let entered = match (cursor, serde_json::from_slice::<Source>(&frame.data)?) {
            (None, Source::Snapshot { issues }) => {
                drop(issues);
                Vec::new()
            }
            (Some(_), Source::Page { events }) => {
                ensure!(events.len() <= PAGE_LIMIT, "oversized Shunt page");
                events
                    .into_iter()
                    .filter(|e| matches!(e.membership, Membership::Entered))
                    .map(|e| e.issue_id)
                    .collect()
            }
            _ => bail!("unexpected Shunt source frame"),
        };
        Ok(Read::Frame {
            cursor: id,
            entered,
        })
    }
    pub(crate) async fn still_routed(&self, project: &str, id: Uuid) -> Result<bool> {
        let url = format!("{}/workflow", self.routed_issue(project, &id.to_string())?);
        let res = self
            .request(Method::GET, url)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Shunt unavailable"))?;
        match res.status().as_u16() {
            200 => Ok(true),
            401 | 403 | 404 => Ok(false),
            _ => bail!("Shunt route check unavailable"),
        }
    }
}
