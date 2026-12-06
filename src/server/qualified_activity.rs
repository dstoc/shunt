//! Read-only project-qualified actor stream.

use super::*;
use crate::store::actor_activity::{
    QUALIFIED_RESUME_TOKEN_LEN, QualifiedActorEvent, QualifiedActorIssue,
};
use axum::{Extension, extract::RawQuery};

const STREAM_LIMIT: usize = 4;
const SNAPSHOT_BYTES: usize = 256 * 1024;
const PAGE_BYTES: usize = 16 * 1024;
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
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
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
    if json.len() + token.len() + "id: \ndata: \n\n".len() > limit {
        return Err(ApiError::Domain(Error::Conflict(
            "qualified activity frame exceeds its byte limit",
        )));
    }
    Ok(Event::default().id(token).data(json))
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

async fn frame_still_authorized(app: &App, scope: Arc<Scope>, token: String) -> bool {
    // Authorization is checked again after serialization. Revocation can
    // still race delivery once bytes have entered the HTTP stack.
    app.db(move |db| {
        db.open_qualified_actor_resume(&scope.key, &scope.actor, &scope.project, &token)?;
        Ok(())
    })
    .await
    .is_ok()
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
    let scope = Arc::new(Scope {
        key,
        actor,
        project,
    });
    if query.is_some_and(|query| !query.is_empty()) {
        return Err(ApiError::Domain(Error::Invalid(
            "qualified activity does not accept query parameters",
        )));
    }
    let resume = resume_header(&headers)?;
    let Ok(permit) = slots.try_acquire_owned() else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            "qualified activity stream limit reached",
        )
            .into_response());
    };
    let initial_scope = Arc::clone(&scope);
    let (mut position, initial) = if let Some(token) = resume {
        let position = app
            .db(move |db| {
                db.open_qualified_actor_resume(
                    &initial_scope.key,
                    &initial_scope.actor,
                    &initial_scope.project,
                    &token,
                )
            })
            .await?;
        (position, None)
    } else {
        let (snapshot, token) = app
            .db(move |db| {
                let snapshot = db.qualified_actor_snapshot(
                    &initial_scope.key,
                    &initial_scope.actor,
                    &initial_scope.project,
                )?;
                let token = db.seal_qualified_actor_resume(
                    &initial_scope.key,
                    &initial_scope.actor,
                    &initial_scope.project,
                    &snapshot.position,
                )?;
                Ok((snapshot, token))
            })
            .await?;
        let event = frame(
            Frame::Snapshot {
                issues: snapshot.issues,
            },
            &token,
            SNAPSHOT_BYTES,
        )?;
        (snapshot.position, Some((event, token)))
    };

    let stopped = app.stopped.clone();
    let mut wake = app.wake.subscribe();
    let stream = async_stream::stream! {
        let _permit = permit;
        if let Some((event, token)) = initial {
            if !frame_still_authorized(&app, Arc::clone(&scope), token).await {
                return;
            }
            yield Ok::<Event, std::io::Error>(event);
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
            match next {
                Ok(Some((page, token))) => {
                    let Ok(event) = frame(Frame::Page { events: page.events, more: page.more }, &token, PAGE_BYTES) else {
                        break;
                    };
                    if !frame_still_authorized(&app, Arc::clone(&scope), token).await {
                        break;
                    }
                    position = page.position;
                    yield Ok(event);
                }
                Ok(None) => tokio::select! {
                    _ = wake.changed() => {},
                    _ = tokio::time::sleep(IDLE_POLL) => {},
                },
                Err(_) => break,
            }
        }
    };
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
