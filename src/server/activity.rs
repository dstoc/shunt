use super::*;
use crate::store::actor_activity::{ActorEvent, ActorIssue};
use serde::{Deserialize, Serialize};
use shunt::{activity::IssueQuery, workflow::WorkflowStateId};
use tokio::sync::OwnedSemaphorePermit;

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
    subscribe_feed(app, key, options, Source::LegacyIssue(id), None).await
}

pub(super) async fn subscribe_actor(
    State(app): State<App>,
    headers: HeaderMap,
    Query(options): Query<Options>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    subscribe_feed(app, key, options, Source::Actor, None).await
}

pub(super) async fn subscribe_direct_issue(
    app: App,
    key: String,
    options: Options,
    project: String,
    reference: String,
    permit: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    subscribe_feed(
        app,
        key,
        options,
        Source::DirectIssue { project, reference },
        Some(permit),
    )
    .await
}

enum Source {
    LegacyIssue(Uuid),
    DirectIssue { project: String, reference: String },
    Actor,
}

enum Feed {
    Issue(crate::store::activity::Subscription),
    Actor(crate::store::actor_activity::ActorActivity),
}

#[derive(Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(rename = "WatchFrame")]
pub(crate) enum Frame<'a> {
    Opened {
        high_water: i64,
    },
    Snapshot {
        high_water: i64,
        #[serde(flatten)]
        snapshot: Snapshot<'a>,
    },
    Replay {
        event: WatchEvent,
    },
    Tail {
        event: WatchEvent,
    },
    Checkpoint {
        phase: Phase,
        through: i64,
    },
}

#[derive(Serialize, ts_rs::TS)]
#[serde(untagged)]
pub(crate) enum Snapshot<'a> {
    Issue { issue: &'a Option<WorkflowView> },
    Queue { issues: &'a [ActorIssue] },
}

#[derive(Serialize, ts_rs::TS)]
#[serde(untagged)]
pub(crate) enum WatchEvent {
    Issue(IssueActivity),
    Queue(ActorEvent),
}

#[derive(Clone, Copy, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Replay,
    Tail,
}

pub(super) fn sse_frame(frame: impl Serialize) -> std::io::Result<Event> {
    // Keep the existing JSON object ordering, including nested projections.
    let data = serde_json::to_value(frame).map_err(std::io::Error::other)?;
    Event::default()
        .json_data(data)
        .map_err(std::io::Error::other)
}

async fn frame_still_authorized(app: &App, subscription: Arc<Feed>) -> Result<(), ApiError> {
    app.db(move |db| match subscription.as_ref() {
        Feed::Issue(s) => db.check_issue_subscription(s),
        Feed::Actor(s) => db.check_actor_activity(s),
    })
    .await
}

async fn subscribe_feed(
    app: App,
    key: String,
    mut options: Options,
    source: Source,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<Response, ApiError> {
    let state = options.state.take();
    let kind = options.kind.take();
    let snapshot = options.snapshot;
    let subscription = Arc::new(
        app.db(move |db| match source {
            Source::LegacyIssue(issue_id) => db
                .open_activity(
                    &key,
                    IssueQuery {
                        issue_id,
                        state,
                        kind,
                    },
                )
                .map(Feed::Issue),
            Source::DirectIssue { project, reference } => db
                .open_direct_issue_activity(&key, &project, &reference, state, kind)
                .map(Feed::Issue),
            Source::Actor => db
                .open_actor_activity(&key, snapshot, state, kind)
                .map(Feed::Actor),
        })
        .await?,
    );
    let (high_water, replay_floor) = match subscription.as_ref() {
        Feed::Issue(subscription) => (subscription.high_water, subscription.replay_floor),
        Feed::Actor(subscription) => (subscription.high_water, subscription.replay_floor),
    };
    let history_end = options.history_through.unwrap_or(high_water);
    let history_requested = options.after.is_some()
        || options.since.is_some()
        || options.until.is_some()
        || options.history_through.is_some();
    // Zero starts a new replay at the earliest permitted boundary. A
    // nonzero checkpoint predating the current grant must be re-snapshotted.
    let mut cursor = match options.after {
        Some(0) => replay_floor,
        Some(after) => after,
        None if history_requested => replay_floor,
        None => high_water,
    };
    if cursor < 0
        || history_end < 0
        || options
            .since
            .zip(options.until)
            .is_some_and(|(a, b)| a >= b)
    {
        return Err(ApiError::Domain(Error::Invalid("invalid activity bounds")));
    }
    if cursor < replay_floor || history_end < replay_floor {
        return Err(ApiError::Domain(Error::Conflict(
            "activity cursor predates current grant; request a fresh snapshot",
        )));
    }
    if cursor > high_water || history_end > high_water {
        return Err(ApiError::Domain(Error::Conflict(
            "activity cursor ahead of log; request a fresh snapshot",
        )));
    }

    let stopped = app.stopped.clone();
    let mut wake = app.wake.subscribe();
    let stream = async_stream::stream! {
        let _permit = permit;
        let opened = if options.snapshot {
            let snapshot = match subscription.as_ref() {
                Feed::Issue(s) => Snapshot::Issue { issue: &s.issue },
                Feed::Actor(s) => Snapshot::Queue { issues: &s.issues },
            };
            Frame::Snapshot { high_water, snapshot }
        } else {
            Frame::Opened { high_water }
        };
        let opened = sse_frame(opened);
        if frame_still_authorized(&app, Arc::clone(&subscription)).await.is_err() {
            return;
        }
        yield opened;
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
                        let events=page.events.into_iter().map(WatchEvent::Issue).collect::<Vec<_>>();
                        Ok((events,page.through,None))
                    }
                    Feed::Actor(s)=>{
                        let (window,position)=match continuation {
                            Some((window,pos))=>(window,Some(pos)),
                            None=>(db.activity_page_end(cursor,ceiling)?,None)
                        };
                        let page=db.actor_activity_page(s,cursor,window,position,since,until)?;
                        let events=page.events.into_iter().map(WatchEvent::Queue).collect();
                        Ok((events,page.through,page.more.map(|position|(window,position))))
                    }
                }
            }).await;
            let (events, through, more) = match result {
                Ok(result) => result,
                Err(ApiError::Domain(Error::Unauthorized)) => break,
                Err(_) => { yield Err(std::io::Error::other("activity read failed")); break; }
            };
            let phase = if replay { Phase::Replay } else { Phase::Tail };
            for activity in events {
                let message = match phase {
                    Phase::Replay => Frame::Replay { event: activity },
                    Phase::Tail => Frame::Tail { event: activity },
                };
                let encoded = sse_frame(message);
                if frame_still_authorized(&app, Arc::clone(&subscription)).await.is_err() {
                    return;
                }
                yield encoded;
            }
            if let Some(more)=more {
                partial=Some(more);
                continue;
            }
            if through > cursor {
                cursor = through;
                let checkpoint = sse_frame(Frame::Checkpoint { phase, through: cursor });
                if frame_still_authorized(&app, Arc::clone(&subscription)).await.is_err() {
                    return;
                }
                yield checkpoint;
            } else {
                tokio::select! {
                    _ = wake.changed() => {},
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {},
                }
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
