//! One project-qualified issue route for members, integrations, and admitted runs.

use super::*;
use crate::store::{
    issue_watch::{RunIssueChange, Subscription},
    issues::AgentIssueView,
};
use axum::{Extension, http::Uri, response::sse::Event};
use serde::{Deserialize, Serialize};
use std::io;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

const STREAM_LIMIT: usize = 8;
const IDLE_CHECK: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Slots {
    run: Arc<Semaphore>,
    direct: Arc<Semaphore>,
    integration: Arc<Semaphore>,
}

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        "/v1/projects/{project}/issues/{id}/activity",
        get(subscribe).layer(Extension(Slots {
            run: Arc::new(Semaphore::new(STREAM_LIMIT)),
            direct: Arc::new(Semaphore::new(STREAM_LIMIT)),
            integration: Arc::new(Semaphore::new(STREAM_LIMIT)),
        })),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    run_id: Uuid,
    execution_id: Uuid,
    #[serde(default)]
    snapshot: bool,
    after: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(rename = "RunIssueWatchFrame")]
pub(crate) enum Frame<'a> {
    Opened {
        high_water: &'a str,
    },
    Snapshot {
        high_water: &'a str,
        issue: &'a AgentIssueView,
    },
    Replay {
        event: RunIssueChange,
    },
    Tail {
        event: RunIssueChange,
    },
    Checkpoint {
        phase: activity::Phase,
        through: String,
    },
}

fn stream_failure() -> io::Error {
    io::Error::other("run issue watch interrupted")
}

fn stream_read<T>(result: Result<T, ApiError>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ApiError::Domain(Error::Unauthorized | Error::Missing)) => Ok(None),
        Err(_) => Err(stream_failure()),
    }
}

async fn authorize(app: &App, sub: &Arc<Subscription>) -> io::Result<bool> {
    let sub = Arc::clone(sub);
    Ok(stream_read(app.db(move |db| db.check_run_issue_watch(&sub)).await)?.is_some())
}

fn encode(frame: Frame<'_>) -> io::Result<Event> {
    activity::sse_frame(frame).map_err(|_| stream_failure())
}

async fn subscribe(
    State(app): State<App>,
    Extension(slots): Extension<Slots>,
    Path((project, issues::BareIssuePath(issue))): Path<(String, issues::BareIssuePath)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let key = bearer(&headers);
    if let Ok(key) = &key
        && crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration)
    {
        let Ok(permit) = slots.integration.try_acquire_owned() else {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                "integration issue watch limit reached",
            )
                .into_response());
        };
        return super::qualified_activity::subscribe_issue(
            app,
            key.clone(),
            project,
            issue,
            uri,
            headers,
            permit,
        )
        .await;
    }
    let Query(options) = match Query::<Options>::try_from_uri(&uri) {
        Ok(run) => run,
        Err(run_error) => {
            // Credential shape only preserves the original parser for run,
            // and runner requests. The store authenticates all callers
            // before resolving a project or issue.
            let Ok(key) = key else {
                return Ok(run_error.into_response());
            };
            if matches!(
                crate::api_key::Kind::of(&key),
                Some(crate::api_key::Kind::Run | crate::api_key::Kind::Runner)
            ) {
                return Ok(run_error.into_response());
            }
            let Query(direct) = match Query::<activity::Options>::try_from_uri(&uri) {
                Ok(direct) => direct,
                Err(error) => return Ok(error.into_response()),
            };
            let Ok(permit) = slots.direct.try_acquire_owned() else {
                return Ok((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "direct issue watch limit reached",
                )
                    .into_response());
            };
            return activity::subscribe_direct_issue(app, key, direct, project, issue, permit)
                .await;
        }
    };
    let key = key?;
    let Ok(permit) = slots.run.try_acquire_owned() else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            "run issue watch limit reached",
        )
            .into_response());
    };
    subscribe_run(app, key, project, issue, options, permit).await
}

async fn subscribe_run(
    app: App,
    key: String,
    project: String,
    issue: String,
    options: Options,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let sub = Arc::new(
        app.db(move |db| {
            db.open_run_issue_watch(
                key,
                (options.run_id, options.execution_id),
                &project,
                &issue,
                options.after.as_deref(),
                options.snapshot,
            )
        })
        .await?,
    );
    let stopped = app.stopped.clone();
    let mut wake = app.wake.subscribe();
    let stream = async_stream::try_stream! {
        let _permit = permit;
        let first = encode(match &sub.issue {
            Some(issue) => Frame::Snapshot { high_water: &sub.opening_token, issue },
            None => Frame::Opened { high_water: &sub.opening_token },
        })?;
        if !authorize(&app, &sub).await? { return; }
        yield first;
        let mut scanned = sub.after;
        loop {
            let replay = scanned < sub.opening;
            let ceiling = replay.then_some(sub.opening);
            let page_sub = Arc::clone(&sub);
            let result = app.db(move |db| db.run_issue_watch_page(&page_sub, scanned, ceiling)).await;
            let Some(page) = stream_read(result)? else { return; };
            let phase = if replay { activity::Phase::Replay } else { activity::Phase::Tail };
            for (event, through) in page.events {
                let frame = encode(if replay { Frame::Replay { event } } else { Frame::Tail { event } })?;
                if !authorize(&app, &sub).await? { return; }
                yield frame;
                // Checkpoint each visible change rather than each scan page.
                let checkpoint = encode(Frame::Checkpoint { phase, through })?;
                if !authorize(&app, &sub).await? { return; }
                yield checkpoint;
            }
            if page.scanned > scanned {
                scanned = page.scanned;
                // A historical span with no visible changes emits no checkpoint.
                tokio::task::yield_now().await;
            } else {
                tokio::select! {
                    _ = wake.changed() => {},
                    _ = tokio::time::sleep(IDLE_CHECK) => {},
                }
            }
        }
    };
    let stream = stream.map(|item: io::Result<Event>| item);
    // Idle polls recheck execution authority; there are no heartbeat frames.
    let mut response = Sse::new(stream.take_until(stopped.wait())).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_close_is_reserved_for_confirmed_loss_of_authority() {
        for known in [Error::Unauthorized, Error::Missing] {
            assert!(matches!(
                stream_read::<()>(Err(ApiError::Domain(known))),
                Ok(None)
            ));
        }
        for unexpected in [
            ApiError::Domain(Error::Database(rusqlite::Error::InvalidQuery)),
            ApiError::Domain(Error::InvalidActivity),
            ApiError::Internal,
        ] {
            assert_eq!(
                stream_read::<()>(Err(unexpected)).unwrap_err().to_string(),
                "run issue watch interrupted"
            );
        }
    }
}
