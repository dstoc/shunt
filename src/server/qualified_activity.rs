//! Read-only project-qualified actor stream.

use super::*;
use crate::store::actor_activity::{
    QUALIFIED_RESUME_TOKEN_LEN, QualifiedActorEvent, QualifiedActorIssue,
};
use axum::{Extension, extract::RawQuery};
use std::io;
use tokio::sync::OwnedSemaphorePermit;

const STREAM_LIMIT: usize = 4;
use shunt_api::routed::MAX_QUEUE_SNAPSHOT_BYTES as SNAPSHOT_BYTES;
const PAGE_BYTES: usize = 16 * 1024;
const SSE_OVERHEAD: usize = "id: \ndata: \n\n".len();
const IDLE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

pub(super) fn routes() -> Router<App> {
    Router::new().route(
        "/v1/projects/{project}/activity",
        get(subscribe).layer(Extension(Arc::new(Semaphore::new(STREAM_LIMIT)))),
    )
}

struct Scope {
    key: String,
    actor: String,
    project: String,
    issue: Option<Uuid>,
    queue_titles: bool,
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    #[serde(rename = "snapshot")]
    IssueSnapshot {
        issue: QualifiedActorIssue,
    },
    Snapshot {
        issues: Vec<QualifiedActorIssue>,
    },
    Page {
        events: Vec<QualifiedActorEvent>,
        more: bool,
    },
}

fn frame(data: Frame, token: &str, limit: usize) -> Result<Event, ApiError> {
    let json = serde_json::to_string(&data).map_err(|_| ApiError::Internal)?;
    // Compact JSON has no literal line breaks. Account for both SSE fields
    // and their line endings, plus the blank line that completes the event.
    if json.len() + token.len() + SSE_OVERHEAD > limit {
        return Err(ApiError::Domain(Error::Conflict(
            "qualified activity frame exceeds its byte limit",
        )));
    }
    Ok(Event::default().id(token).data(json))
}

// Keep the entire queue if titles do not fit. Bound the JSON encoder before
// it can allocate an oversized frame, including expansion from escaping.
fn titled_snapshot_frame(mut data: Frame, token: &str) -> Result<Event, ApiError> {
    let budget = SNAPSHOT_BYTES - token.len() - SSE_OVERHEAD;
    let mut bytes = vec![0; budget];
    let mut output = io::Cursor::new(bytes.as_mut_slice());
    match serde_json::to_writer(&mut output, &data) {
        Ok(()) => {
            let len = output.position() as usize;
            bytes.truncate(len);
            let json = String::from_utf8(bytes).map_err(|_| ApiError::Internal)?;
            Ok(Event::default().id(token).data(json))
        }
        Err(error) if error.io_error_kind() == Some(io::ErrorKind::WriteZero) => {
            let Frame::Snapshot { issues } = &mut data else {
                return Err(ApiError::Internal);
            };
            issues.iter_mut().for_each(|issue| issue.title = None);
            frame(data, token, SNAPSHOT_BYTES)
        }
        Err(_) => Err(ApiError::Internal),
    }
}

fn resume_header(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all("last-event-id").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let invalid = || ApiError::Domain(Error::Invalid("invalid qualified actor resume token"));
    if values.next().is_some() || value.len() != QUALIFIED_RESUME_TOKEN_LEN {
        return Err(invalid());
    }
    value
        .to_str()
        .map(|token| Some(token.to_owned()))
        .map_err(|_| invalid())
}

fn open_resume(
    db: &mut Store,
    scope: &Scope,
    token: &str,
) -> Result<crate::store::actor_activity::QualifiedActorPosition, Error> {
    if let Some(issue) = scope.issue {
        db.open_qualified_actor_resume_scoped(
            &scope.key,
            &scope.actor,
            &scope.project,
            Some(issue),
            token,
        )
    } else {
        db.open_qualified_actor_resume(&scope.key, &scope.actor, &scope.project, token)
    }
}

fn stream_failure() -> io::Error {
    io::Error::other("qualified activity stream interrupted")
}

fn stream_read<T>(result: Result<T, ApiError>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ApiError::Domain(Error::Unauthorized | Error::Missing)) => Ok(None),
        Err(_) => Err(stream_failure()),
    }
}

async fn frame_still_authorized(app: &App, scope: Arc<Scope>, token: String) -> io::Result<bool> {
    // Authorization is checked again after serialization. Revocation can
    // still race delivery once bytes have entered the HTTP stack.
    let result = app
        .db(move |db| {
            open_resume(db, &scope, &token)?;
            Ok(())
        })
        .await;
    Ok(stream_read(result)?.is_some())
}

async fn subscribe(
    State(app): State<App>,
    Extension(slots): Extension<Arc<Semaphore>>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = {
        let key = key.clone();
        app.db(move |db| db.integration_actor_name(&key)).await?
    };
    if query.is_some_and(|query| !query.is_empty()) {
        return Err(ApiError::Domain(Error::Invalid(
            "qualified activity does not accept query parameters",
        )));
    }
    let queue_titles = headers
        .get(shunt_api::routed::QUEUE_TITLES_HEADER)
        .is_some_and(|value| value == "true");
    let resume = resume_header(&headers)?;
    if queue_titles && resume.is_some() {
        return Err(ApiError::Domain(Error::Invalid(
            "titled queue snapshots do not support resume",
        )));
    }
    let scope = Arc::new(Scope {
        key,
        actor,
        project,
        issue: None,
        queue_titles,
    });
    let Ok(permit) = slots.try_acquire_owned() else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            "qualified activity stream limit reached",
        )
            .into_response());
    };
    subscribe_scoped(app, scope, resume, permit).await
}

pub(super) async fn subscribe_issue(
    app: App,
    key: String,
    project: String,
    reference: String,
    uri: axum::http::Uri,
    headers: HeaderMap,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    if uri.query().is_some_and(|query| !query.is_empty()) {
        return Err(ApiError::Domain(Error::Invalid(
            "qualified activity does not accept query parameters",
        )));
    }
    let resume = resume_header(&headers)?;
    let scope = app
        .db(move |db| {
            let actor = db.integration_actor_name(&key)?;
            let issue =
                db.resolve_qualified_actor_issue_watch(&key, &actor, &project, &reference)?;
            Ok(Scope {
                key,
                actor,
                project,
                issue: Some(issue),
                queue_titles: false,
            })
        })
        .await?;
    subscribe_scoped(app, Arc::new(scope), resume, permit).await
}

async fn subscribe_scoped(
    app: App,
    scope: Arc<Scope>,
    resume: Option<String>,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let initial_scope = Arc::clone(&scope);
    let (mut position, initial) = if let Some(token) = resume {
        let position = app
            .db(move |db| open_resume(db, &initial_scope, &token))
            .await?;
        (position, None)
    } else {
        let (position, snapshot, token) = app
            .db(move |db| {
                let Scope {
                    key,
                    actor,
                    project,
                    issue,
                    queue_titles,
                } = initial_scope.as_ref();
                let (position, frame) = if let Some(id) = issue {
                    let (position, issue) =
                        db.qualified_actor_issue_snapshot(key, actor, project, *id)?;
                    (position, Frame::IssueSnapshot { issue })
                } else {
                    let snapshot =
                        db.qualified_actor_snapshot(key, actor, project, *queue_titles)?;
                    (
                        snapshot.position,
                        Frame::Snapshot {
                            issues: snapshot.issues,
                        },
                    )
                };
                let token = db.seal_qualified_actor_resume(key, actor, project, &position)?;
                Ok((position, frame, token))
            })
            .await?;
        let event = if scope.queue_titles {
            titled_snapshot_frame(snapshot, &token)?
        } else {
            frame(snapshot, &token, SNAPSHOT_BYTES)?
        };
        (position, Some((event, token)))
    };

    let stopped = app.stopped.clone();
    let mut wake = app.wake.subscribe();
    let stream = async_stream::try_stream! {
        let _permit = permit;
        if let Some((event, token)) = initial {
            if !frame_still_authorized(&app, Arc::clone(&scope), token).await? {
                return;
            }
            yield event;
            if scope.queue_titles {
                return;
            }
        }
        loop {
            let poll_scope = Arc::clone(&scope);
            let prior = position.clone();
            let next = app.db(move |db| {
                let page = db.qualified_actor_replay(&poll_scope.key, &poll_scope.actor, &poll_scope.project, &prior)?;
                if page.events.is_empty() {
                    return Ok(None);
                }
                let token = db.seal_qualified_actor_resume(
                    &poll_scope.key, &poll_scope.actor, &poll_scope.project, &page.position,
                )?;
                Ok(Some((page, token)))
            }).await;
            let Some(next) = stream_read(next)? else { return; };
            match next {
                Some((page, token)) => {
                    let event = frame(Frame::Page { events: page.events, more: page.more }, &token, PAGE_BYTES)
                        .map_err(|_| stream_failure())?;
                    if !frame_still_authorized(&app, Arc::clone(&scope), token).await? {
                        return;
                    }
                    position = page.position;
                    yield event;
                }
                None => tokio::select! {
                    _ = wake.changed() => {},
                    _ = tokio::time::sleep(IDLE_POLL) => {},
                },
            }
        }
    };
    let stream = stream.map(|item: io::Result<Event>| item);
    let mut response = Sse::new(stream.take_until(stopped.wait()))
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

#[cfg(test)]
mod tests;
