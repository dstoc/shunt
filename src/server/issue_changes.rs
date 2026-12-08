//! Integration watch without issue snapshots or unfiltered activity.

use super::*;
use crate::store::issue_changes::{IssueChange, RESUME_TOKEN_LEN, Subscription};
use axum::{Extension, extract::RawQuery};
use std::io;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

const STREAM_LIMIT: usize = 4;
const IDLE_POLL: Duration = Duration::from_millis(250);

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/projects/{project}/changes", get(project_feed))
        .route(
            "/v1/projects/{project}/issues/{id}/changes",
            get(issue_feed),
        )
        .layer(Extension(Arc::new(Semaphore::new(STREAM_LIMIT))))
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Opened,
    Change { event: IssueChange },
}

fn resume_header(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all("last-event-id").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let invalid = || ApiError::Domain(Error::Invalid("invalid issue changes checkpoint"));
    if values.next().is_some() || value.len() != RESUME_TOKEN_LEN {
        return Err(invalid());
    }
    value
        .to_str()
        .map(|token| Some(token.to_owned()))
        .map_err(|_| invalid())
}

fn permit(slots: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    slots.try_acquire_owned().map_err(|_| ApiError::Busy)
}

async fn project_feed(
    State(app): State<App>,
    Extension(slots): Extension<Arc<Semaphore>>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    subscribe(app, permit(slots)?, project, None, query, headers).await
}

async fn issue_feed(
    State(app): State<App>,
    Extension(slots): Extension<Arc<Semaphore>>,
    Path((project, issues::BareIssuePath(issue))): Path<(String, issues::BareIssuePath)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    subscribe(app, permit(slots)?, project, Some(issue), query, headers).await
}

fn stream_failure() -> io::Error {
    io::Error::other("issue changes stream interrupted")
}

fn read<T>(result: Result<T, ApiError>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ApiError::Domain(Error::Unauthorized | Error::Missing)) => Ok(None),
        Err(_) => Err(stream_failure()),
    }
}

async fn still_authorized(app: &App, sub: &Arc<Subscription>) -> io::Result<bool> {
    let sub = Arc::clone(sub);
    Ok(read(
        app.db(move |db| db.check_integration_issue_changes(&sub))
            .await,
    )?
    .is_some())
}

async fn subscribe(
    app: App,
    permit: OwnedSemaphorePermit,
    project: String,
    issue: Option<String>,
    query: Option<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    if query.is_some_and(|query| !query.is_empty()) {
        return Err(ApiError::Domain(Error::Invalid(
            "issue changes does not accept query parameters",
        )));
    }
    let resume = resume_header(&headers)?;
    let subscription = Arc::new(
        app.db(move |db| {
            db.open_integration_issue_changes(&key, &project, issue.as_deref(), resume.as_deref())
        })
        .await?,
    );

    let stopped = app.stopped.clone();
    let mut wake = app.wake.subscribe();
    let stream = async_stream::try_stream! {
        let _permit = permit;
        if let Some(token) = &subscription.opened {
            let frame = activity::sse_frame(Frame::Opened)
                .map_err(|_| stream_failure())?
                .id(token);
            if !still_authorized(&app, &subscription).await? { return; }
            yield frame;
        }
        let mut after = subscription.after;
        loop {
            let sub = Arc::clone(&subscription);
            let result = app.db(move |db| db.integration_issue_changes_page(&sub, after)).await;
            let Some(page) = read(result)? else { return; };
            if page.is_empty() {
                // Hidden activity emits nothing and cannot advance a client checkpoint.
                tokio::select! {
                    _ = wake.changed() => {},
                    _ = tokio::time::sleep(IDLE_POLL) => {},
                }
            } else {
                for record in page {
                    let frame = activity::sse_frame(Frame::Change { event: record.event })
                        .map_err(|_| stream_failure())?
                        .id(record.token);
                    if !still_authorized(&app, &subscription).await? { return; }
                    after = record.position;
                    yield frame;
                }
            }
        }
    };
    let stream = stream.map(|event: io::Result<_>| event);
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
    fn only_confirmed_loss_closes_the_stream_without_error() {
        assert!(
            read::<()>(Err(ApiError::Domain(Error::Unauthorized)))
                .unwrap()
                .is_none()
        );
        for err in [
            ApiError::Domain(Error::Database(rusqlite::Error::InvalidQuery)),
            ApiError::Domain(Error::InvalidActivity),
            ApiError::Internal,
        ] {
            assert_eq!(
                read::<()>(Err(err)).unwrap_err().to_string(),
                "issue changes stream interrupted"
            );
        }
    }
}
