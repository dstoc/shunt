//! Signed webhooks for setup verification, routed work, and coarse issue changes.
mod callback;
mod store;

use crate::api::{
    Api,
    feed::{Occurrence, Read},
    valid_project,
};
use anyhow::{Result, ensure};
use callback::{Https, Post, Receiver};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use store::{Activation, Store};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Mutex;
use uuid::Uuid;

const EVENT: &str = "shunt.test";
const ROUTED: &str = "issue.routed";
const CHANGED: &str = "issue.changed";
const MAX_SUBSCRIPTIONS: i64 = 64;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
#[derive(Debug)]
pub(crate) struct Busy;
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("event service busy")
    }
}
impl std::error::Error for Busy {}
const MAX_ATTEMPTS: u32 = 8;
const MAX_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const VERIFY_CACHE_MS: i64 = 5 * 60 * 1000;
const ROTATION_MS: i64 = 5 * 60 * 1000;

#[derive(Debug)]
pub(crate) struct CallbackError {
    pub(crate) reason: &'static str,
}
impl std::fmt::Display for CallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "callback endpoint error: {}", self.reason)
    }
}
impl std::error::Error for CallbackError {}
impl CallbackError {
    fn timeout() -> Self {
        Self { reason: "timeout" }
    }
    fn unavailable() -> Self {
        Self {
            reason: "unavailable",
        }
    }
    fn challenge() -> Self {
        Self {
            reason: "challenge_failed",
        }
    }
    fn destination() -> Self {
        Self {
            reason: "invalid_destination",
        }
    }
}

fn iso8601(now: i64) -> Result<String> {
    Ok(OffsetDateTime::from_unix_timestamp_nanos(i128::from(now) * 1_000_000)?.format(&Rfc3339)?)
}
fn project_schema() -> Value {
    json!({"type":"object","properties":{"project":{"type":"string","description":"Project ID within this connection's instance."}},"required":["project"],"additionalProperties":false})
}
fn issue_schema() -> Value {
    json!({"type":"object","properties":{"project":{"type":"string"},"issue":{"type":"string","format":"uuid"}},"required":["project","issue"],"additionalProperties":false})
}
fn catalog() -> Value {
    let mut change_payload = issue_schema();
    change_payload["properties"]["kind"] = json!({"enum":["created","updated"]});
    change_payload["required"] = json!(["project", "issue", "kind"]);
    json!({"events":[{"name":EVENT,"description":"Receive one synthetic event to verify this private connection. No issue data is included.","delivery":["webhook"],"inputSchema":project_schema(),"payloadSchema":project_schema()},
    {"name":ROUTED,"description":"Receive a notification when an issue enters this integration's queue in the named project. Opening queue contents are not delivered.","delivery":["webhook"],"inputSchema":project_schema(),"payloadSchema":issue_schema()},
    {"name":CHANGED,"description":"Receive coarse creation or update notifications for one public issue UUID in a named project. Requires read-activity.","delivery":["webhook"],"inputSchema":issue_schema(),"payloadSchema":change_payload}]})
}
trait Authority: Send + Sync {
    fn binding(&self) -> &str;
    fn feed(
        &self,
        project: &str,
        issue: Option<Uuid>,
        cursor: Option<&str>,
    ) -> impl Future<Output = Result<Read>> + Send;
    fn current(&self, project: &str, issue: Uuid) -> impl Future<Output = Result<bool>> + Send;
    fn allows(&self, project: &str) -> impl Future<Output = Result<bool>> + Send;
}
impl Authority for Api {
    async fn feed(&self, project: &str, issue: Option<Uuid>, cursor: Option<&str>) -> Result<Read> {
        if let Some(issue) = issue {
            self.changes_frame(project, issue, cursor).await
        } else {
            self.routed_frame(project, cursor).await
        }
    }
    async fn current(&self, project: &str, issue: Uuid) -> Result<bool> {
        self.still_routed(project, issue).await
    }
    fn binding(&self) -> &str {
        self.binding_id()
    }
    async fn allows(&self, project: &str) -> Result<bool> {
        self.authorize_project(project).await
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFilter {
    project: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueFilter {
    project: String,
    issue: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    mode: String,
    url: String,
    secret: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Params {
    name: String,
    arguments: Value,
    delivery: Target,
    cursor: Option<String>,
    ttl_ms: Option<i64>,
}

pub(crate) struct Events(Engine<Api, Https>);
impl Events {
    pub(crate) fn open(state_path: &Path, callback_origin: &str, api: Api) -> Result<Self> {
        Ok(Self(Engine::open(
            state_path,
            callback_origin,
            api,
            Https,
            Arc::new(|| {
                Ok(i64::try_from(
                    SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                )?)
            }),
        )?))
    }
    pub(crate) async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.0.rpc(method, params).await
    }
    pub(crate) async fn ingest(&self) -> Result<()> {
        self.0.ingest().await
    }
    pub(crate) async fn pump(&self) -> Result<()> {
        self.0.pump().await
    }
}

type Clock = Arc<dyn Fn() -> Result<i64> + Send + Sync>;
struct Engine<A, R> {
    api: A,
    receiver: R,
    origin: String,
    store: Mutex<Store>,
    now: Clock,
}
impl<A: Authority, R: Receiver> Engine<A, R> {
    fn open(path: &Path, origin: &str, api: A, receiver: R, now: Clock) -> Result<Self> {
        let origin = callback::origin(origin)?;
        let store = Mutex::new(Store::open(path, api.binding(), &origin)?);
        Ok(Self {
            api,
            receiver,
            origin,
            store,
            now,
        })
    }
    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        if method == "events/list" {
            ensure!(
                params == json!({}) || params == json!({"cursor":null}),
                "invalid event catalog cursor"
            );
            return Ok(catalog());
        }
        let p: Params = serde_json::from_value(params)
            .map_err(|_| anyhow::anyhow!("invalid event arguments"))?;
        ensure!(p.delivery.mode == "webhook", "unknown event or filter");
        let (project, issue) = match p.name.as_str() {
            CHANGED => {
                let filter: IssueFilter = serde_json::from_value(p.arguments)
                    .map_err(|_| anyhow::anyhow!("invalid issue event filter"))?;
                (filter.project, Some(filter.issue))
            }
            EVENT | ROUTED => {
                let filter: ProjectFilter = serde_json::from_value(p.arguments)
                    .map_err(|_| anyhow::anyhow!("invalid project event filter"))?;
                (filter.project, None)
            }
            _ => anyhow::bail!("unknown event or filter"),
        };
        ensure!(valid_project(&project), "unknown event or filter");
        let url = callback::destination(&p.delivery.url, &self.origin)
            .map_err(|_| CallbackError::destination())?;
        // Keep the original preimage for existing subscriptions. UUID aliases
        // for a changed subscription map to the same deterministic identity.
        let key_scope = (self.api.binding(), p.name.as_str(), url.as_str(), &project);
        let identity = if let Some(issue) = issue {
            serde_json::to_vec(&(key_scope, issue))?
        } else {
            serde_json::to_vec(&key_scope)?
        };
        let id = format!(
            "sub_{}",
            hex::encode(ring::digest::digest(&ring::digest::SHA256, &identity))
        );
        // Serialize refresh, unsubscribe, and delivery. Once unsubscribe has returned,
        // no new request can be initiated with the removed subscription or secret.
        let mut store = tokio::time::timeout(LOCK_WAIT, self.store.lock())
            .await
            .map_err(|_| Busy)?;
        let now = (self.now)()?;
        store.cleanup(now)?;
        if method == "events/unsubscribe" {
            ensure!(
                p.delivery.secret.is_none() && p.ttl_ms.is_none() && p.cursor.is_none(),
                "unexpected unsubscribe options"
            );
            store.remove(&id, issue.is_some())?;
            return Ok(json!({}));
        }
        ensure!(method == "events/subscribe", "unknown event method");
        ensure!(
            p.cursor.is_none(),
            "client replay cursors are not supported"
        );
        let ttl = p.ttl_ms.unwrap_or(MAX_TTL_MS);
        ensure!(ttl > 0, "expected a positive subscription lifetime");
        let key = callback::key(p.delivery.secret.as_deref().unwrap_or(""))?;
        // Never contact a subscriber-provided destination before checking Shunt.
        let opening = if matches!(p.name.as_str(), ROUTED | CHANGED) {
            match self.api.feed(&project, issue, None).await? {
                Read::Frame { cursor, events } if events.is_empty() => Some(cursor),
                Read::Denied => {
                    store.remove(&id, issue.is_some())?;
                    anyhow::bail!("project access denied")
                }
                _ => anyhow::bail!("invalid routed opening frame"),
            }
        } else {
            if !self.api.allows(&project).await? {
                store.forget_synthetic_project(&project)?;
                anyhow::bail!("project access denied")
            }
            None
        };
        ensure!(store.available(&id)?, "event subscription capacity reached");
        let verified_at = if let Some(t) = store.cached_verification(url.as_str(), &key, now)? {
            t
        } else {
            callback::verify(&self.receiver, &url, &id, &key, (self.now)()?).await?;
            (self.now)()?
        };
        let now = (self.now)()?;
        let expiration = now
            .checked_add(ttl.min(MAX_TTL_MS))
            .ok_or_else(|| anyhow::anyhow!("invalid subscription expiration"))?;
        store.activate(
            Activation {
                id: &id,
                project: &project,
                url: url.as_str(),
                key: &key,
                expiration,
                verified_at,
                opening_cursor: opening.as_deref(),
                issue,
            },
            now,
        )?;
        Ok(json!({"id":id,"refreshBefore":iso8601(expiration)?,"cursor":null,"truncated":false}))
    }

    async fn ingest(&self) -> Result<()> {
        let Some(feed) = self.store.lock().await.next_feed((self.now)()?)? else {
            return Ok(());
        };
        // No SQLite lock while a resumed SSE connection waits for its first page.
        // Invalid checkpoints get a quiet opening; transient errors leave the cursor untouched.
        let read = match self
            .api
            .feed(&feed.project, feed.issue, Some(&feed.cursor))
            .await
        {
            Ok(Read::Reset) => {
                let fresh = self.api.feed(&feed.project, feed.issue, None).await;
                if matches!(&fresh, Ok(Read::Frame { .. })) {
                    crate::activity(format_args!("event_source outcome=checkpoint_reset"));
                }
                fresh
            }
            other => other,
        };
        let mut store = self.store.lock().await;
        match read {
            Ok(Read::Frame { cursor, events }) => {
                store.accept(&feed, &cursor, &events, (self.now)()?)
            }
            Ok(Read::Denied) => store.forget_feed(&feed),
            _ => Ok(()),
        }
    }
    async fn pump(&self) -> Result<()> {
        let store = self.store.lock().await;
        let now = (self.now)()?;
        store.cleanup(now)?;
        let Some(mut job) = store.next(now)? else {
            return Ok(());
        };
        // Charge the bounded retry before I/O so process death does not reset it.
        let delay = 1000_i64 << job.attempts.min(7);
        store.begin_attempt(&job, now.saturating_add(delay))?;
        match if let Some(issue) = job.issue {
            if let Some(change) = &job.change {
                // Re-read the first event after its stored predecessor. Shunt
                // validates that checkpoint against the *current* scope and
                // rechecks visibility when emitting a matching change frame.
                match self
                    .api
                    .feed(&job.project, Some(issue), Some(&change.after))
                    .await
                {
                    Ok(Read::Frame { events, .. }) => Ok(events
                        == [Occurrence::Changed {
                            issue,
                            kind: change.kind,
                        }]),
                    Ok(Read::Denied | Read::Reset) => Ok(false),
                    Ok(Read::Idle) => Err(anyhow::anyhow!("issue change proof unavailable")),
                    Err(err) => Err(err),
                }
            } else {
                self.api.current(&job.project, issue).await
            }
        } else {
            self.api.allows(&job.project).await
        } {
            Ok(true) => {}
            Ok(false) => {
                if job.issue.is_some() {
                    store.settle(&job, "no_longer_authorized")?
                } else {
                    store.forget_synthetic_project(&job.project)?
                }
                return Ok(());
            }
            Err(_) => {
                store.defer(&job, (self.now)()?.saturating_add(delay))?;
                return Ok(());
            }
        }
        let now = (self.now)()?;
        if job.expires <= now {
            store.remove(&job.subscription, job.change.is_some())?;
            return Ok(());
        }
        let url = callback::destination(&job.url, &self.origin)?;
        let previous = job.previous.as_deref().filter(|_| job.previous_until > now);
        let msg = Post::signed(
            job.event_id.clone(),
            &job.subscription,
            now,
            std::mem::take(&mut job.body),
            &job.current,
            previous,
            false,
        );
        let terminal = match self.receiver.post(&url, msg).await {
            Ok(reply) => match reply.status {
                200..=299 => {
                    store.settle(&job, "received")?;
                    None
                }
                410 => {
                    store.remove(&job.subscription, job.change.is_some())?;
                    Some("receiver_gone")
                }
                408 | 425 | 429 | 500..=599 => {
                    store.defer(&job, (self.now)()?.saturating_add(delay))?;
                    None
                }
                status => {
                    let outcome = if status == 413 {
                        "payload_rejected"
                    } else {
                        "rejected"
                    };
                    store.settle(&job, outcome)?;
                    Some(outcome)
                }
            },
            Err(e) if e.reason == "invalid_destination" => {
                store.settle(&job, "destination_rejected")?;
                Some("destination_rejected")
            }
            Err(_) => {
                store.defer(&job, (self.now)()?.saturating_add(delay))?;
                None
            }
        };
        if let Some(outcome) = terminal {
            crate::activity(format_args!("event_delivery outcome={outcome}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
