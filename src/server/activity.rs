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
    subscribe_feed(app, key, options, Some(id)).await
}

pub(super) async fn subscribe_actor(
    State(app): State<App>,
    headers: HeaderMap,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    subscribe_feed(app, key, options, None).await
}

enum Feed {
    Issue(crate::store::activity::Subscription),
    Actor(crate::store::actor_activity::ActorActivity),
}

async fn subscribe_feed(
    app: App,
    key: String,
    mut options: Options,
    id: Option<Uuid>,
) -> Result<Response, ApiError> {
    let state = options.state.take();
    let kind = options.kind.take();
    let snapshot = options.snapshot;
    let subscription = Arc::new(
        app.db(move |db| match id {
            Some(issue_id) => db
                .open_activity(
                    &key,
                    IssueQuery {
                        issue_id,
                        state,
                        kind,
                    },
                )
                .map(Feed::Issue),
            None => db
                .open_actor_activity(&key, snapshot, state, kind)
                .map(Feed::Actor),
        })
        .await?,
    );
    let high_water = match subscription.as_ref() {
        Feed::Issue(subscription) => subscription.high_water,
        Feed::Actor(subscription) => subscription.high_water,
    };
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
            match subscription.as_ref() {
                Feed::Issue(s) => json!({"type":"snapshot","high_water":high_water,"issue":s.issue}),
                Feed::Actor(s) => json!({"type":"snapshot","high_water":high_water,"issues":s.issues}),
            }
        } else {
            json!({"type":"opened","high_water":high_water})
        };
        yield Event::default().json_data(opened).map_err(std::io::Error::other);
        let mut partial=None;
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
            let continuation=partial.take();
            let result = app.db(move |db| -> Result<_,Error> {
                match sub.as_ref() {
                    Feed::Issue(s)=>{
                        let page=db.activity_page(s,cursor,ceiling,since,until)?;
                        let events=page.events.into_iter().map(serde_json::to_value).collect::<serde_json::Result<Vec<_>>>()?;
                        Ok((events,page.through,None))
                    }
                    Feed::Actor(s)=>{
                        let (window,position)=match continuation {
                            Some((window,pos))=>(window,Some(pos)),
                            None=>(db.activity_page_end(cursor,ceiling)?,None)
                        };
                        let page=db.actor_activity_page(s,cursor,window,position,since,until)?;
                        Ok((page.events,page.through,page.more.map(|position|(window,position))))
                    }
                }
            }).await;
            let Ok((events,through,more)) = result else {
                yield Err(std::io::Error::other("activity read failed"));
                break;
            };
            let phase = if replay { "replay" } else { "tail" };
            for activity in events {
                let message = json!({"type": phase, "event": activity});
                yield Event::default().json_data(message).map_err(std::io::Error::other);
            }
            if let Some(more)=more {
                partial=Some(more);
                continue;
            }
            if through > cursor {
                cursor = through;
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
