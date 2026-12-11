use super::*;
use crate::run_logs::{CONTENT_TYPE, Frame, LogStatus};
use axum::{
    Extension,
    body::{Body, Bytes},
};
use std::{io, time::Duration};

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/agents/{id}/logs", get(logs))
        .layer(Extension(Arc::new(Semaphore::new(16))))
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Filter {
    after: u32,
    follow: bool,
}

fn as_line(frame: Frame) -> io::Result<Bytes> {
    let mut bytes = serde_json::to_vec(&frame).map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes.into())
}

async fn logs(
    State(app): State<App>,
    Extension(slots): Extension<Arc<Semaphore>>,
    Path(run): Path<Uuid>,
    Query(filter): Query<Filter>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let key: Arc<str> = bearer(&headers)?.into();
    let read_key = Arc::clone(&key);
    let initial = app.db(move |db| db.run_log_head(&read_key, run)).await?;
    if filter.after > initial.last {
        return Err(ApiError::Domain(Error::Invalid(
            "run log checkpoint is ahead of the log",
        )));
    }
    let permit = slots.try_acquire_owned().map_err(|_| ApiError::Busy)?;
    let stopped = app.stopped.clone();
    let stream = async_stream::try_stream! {
        let _permit = permit;
        let until = (!filter.follow).then_some(initial.last);
        let mut after = filter.after;
        let mut heartbeat = tokio::time::Instant::now();
        loop {
            let read_key = Arc::clone(&key);
            let result = app.db(move |db| db.run_log_page(&read_key, run, after, until)).await;
            let (head, page) = result.map_err(|_| io::Error::other("run log stream interrupted"))?;
            if !page.is_empty() {
                for chunk in page {
                    if after.checked_add(1) != Some(chunk.sequence) {
                        Err(io::Error::other("discontinuous run log"))?;
                    }
                    after = chunk.sequence;
                    yield as_line(Frame::Chunk { chunk })?;
                }
                heartbeat = tokio::time::Instant::now();
            } else if !filter.follow || head.status != LogStatus::Active {
                if after != until.unwrap_or(head.last) {
                    Err(io::Error::other("discontinuous run log"))?;
                }
                // A snapshot opened while active stays active even if the run
                // settled while streaming. Otherwise use the final page's evidence.
                let status = if !filter.follow && initial.status == LogStatus::Active {
                    LogStatus::Active
                } else {
                    head.status
                };
                yield as_line(Frame::End { sequence: after, status })?;
                return;
            } else {
                if heartbeat.elapsed() >= Duration::from_secs(5) {
                    yield as_line(Frame::Heartbeat)?;
                    heartbeat = tokio::time::Instant::now();
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
    .map(|frame: io::Result<Bytes>| frame);
    Ok((
        [
            (header::CONTENT_TYPE, CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(stream.take_until(stopped.wait())),
    )
        .into_response())
}
