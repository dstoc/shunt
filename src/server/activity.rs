use super::*;
use serde::Deserialize;
use serde_json::json;
use shunt::{activity::IssueQuery, workflow::WorkflowStateId};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Options {
    snapshot: bool,
    state: Option<WorkflowStateId>,
    kind: Option<String>,
    after: Option<i64>,
    since: Option<i64>,
    until: Option<i64>,
    // When resuming a time-filtered replay, retain the original high water.
    history_through: Option<i64>,
}

pub(super) async fn subscribe(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = IssueQuery {
        issue_id: id,
        state: options.state,
        kind: options.kind,
    };
    let subscription = Arc::new(app.db(move |db| db.open_activity(&key, query)).await?);
    let high_water = subscription.high_water;
    let history_end = options.history_through.unwrap_or(high_water);
    let history_requested = options.after.is_some()
        || options.since.is_some()
        || options.until.is_some()
        || options.history_through.is_some();
    let mut cursor = options
        .after
        .unwrap_or(if history_requested { 0 } else { high_water });
    if cursor < 0
        || history_end < 0
        || options
            .since
            .zip(options.until)
            .is_some_and(|(a, b)| a >= b)
    {
        return Err(ApiError::Domain(Error::Invalid("invalid activity bounds")));
    }
    if cursor > high_water || history_end > high_water {
        return Err(ApiError::Domain(Error::Conflict(
            "activity cursor ahead of log; request a fresh snapshot",
        )));
    }

    let stopped = app.stopped.clone();
    let stream = async_stream::stream! {
        let opened = if options.snapshot {
            json!({"type":"snapshot","high_water":high_water,"issue":subscription.issue})
        } else {
            json!({"type":"opened","high_water":high_water})
        };
        yield Event::default().json_data(opened).map_err(std::io::Error::other);
        loop {
            // The connection's replay ends at its opening high water. The original
            // historical timestamp bounds apply only through their original cut.
            let replay = cursor < high_water;
            let filtered_history = cursor < history_end;
            let ceiling = if filtered_history {
                Some(history_end)
            } else {
                replay.then_some(high_water)
            };
            let (since, until) = if filtered_history { (options.since, options.until) } else { (None, None) };
            let sub = Arc::clone(&subscription);
            let result = app.db(move |db| db.activity_page(&sub, cursor, ceiling, since, until)).await;
            let Ok(page) = result else {
                yield Err(std::io::Error::other("activity read failed"));
                break;
            };
            let phase = if replay { "replay" } else { "tail" };
            for activity in page.events {
                let message = json!({"type": phase, "event": activity});
                yield Event::default().json_data(message).map_err(std::io::Error::other);
            }
            if page.through > cursor {
                cursor = page.through;
                let checkpoint = json!({"type": "checkpoint", "phase": phase, "through": cursor});
                yield Event::default().json_data(checkpoint).map_err(std::io::Error::other);
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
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
