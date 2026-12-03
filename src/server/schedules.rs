use super::*;
use crate::{
    occurrence::{Cursor, Schedule, Search},
    schedule::{Control, Definition, Trigger, TriggerReceipt},
};

use crate::store::schedules::utc_minute;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/schedule", get(status).post(install))
        .route("/v1/schedule/control", post(control))
        .route("/v1/schedule/trigger", post(trigger))
        .route("/v1/schedule/receipts/{minute}", get(read_receipt))
}

async fn status(State(app): State<App>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(app.db(move |db| db.schedule_status(&key)).await?))
}

async fn install(
    State(app): State<App>,
    h: HeaderMap,
    Json(d): Json<Definition>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    let auth = key.clone();
    app.db(move |db| db.schedule_user(&auth)).await?;
    let d = tokio::task::spawn_blocking(move || {
        Schedule::parse(&d.expression, &d.timezone).map_err(invalid_schedule)?;
        Ok::<_, ApiError>(d)
    })
    .await
    .map_err(|_| ApiError::Internal)??;
    Ok(Json(
        app.db(move |db| db.install_schedule(&key, d, utc_minute()?))
            .await?,
    ))
}

fn invalid_schedule(e: crate::occurrence::Error) -> ApiError {
    use crate::occurrence::Error::*;
    ApiError::Domain(Error::Invalid(match e {
        InvalidPattern => "expected a numeric five-field cron expression",
        UnknownZone => "unknown IANA timezone",
        ImpossibleCalendar => "calendar has no matching date",
        Range | Match => "schedule is outside the supported time range",
    }))
}

async fn control(
    State(app): State<App>,
    h: HeaderMap,
    Json(op): Json<Control>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.schedule_control(&key, op, utc_minute()?))
            .await?,
    ))
}

async fn trigger(
    State(app): State<App>,
    h: HeaderMap,
    Json(request): Json<Trigger>,
) -> Result<Json<TriggerReceipt>, ApiError> {
    let key = bearer(&h)?;
    let wake = app.wake.clone();
    Ok(Json(
        app.db(move |db| {
            let (receipt, created) = db.trigger_schedule(&key, request.request_id)?;
            if created {
                wake.send_replace(());
            }
            Ok(receipt)
        })
        .await?,
    ))
}

async fn read_receipt(
    State(app): State<App>,
    h: HeaderMap,
    Path(minute): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&h)?;
    Ok(Json(
        app.db(move |db| db.timer_receipt(&key, minute)).await?,
    ))
}

pub(super) async fn timer(app: App) {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match evaluate(&app).await {
            Ok(true) => {
                app.wake.send_replace(());
            }
            Ok(false) => (),
            Err(_) => eprintln!("issue timer evaluation failed; retrying"),
        }
    }
}

async fn evaluate(app: &App) -> Result<bool, ApiError> {
    let Some(work) = app.db(|db| db.timer_work(utc_minute()?)).await? else {
        return Ok(false);
    };
    // Only the current UTC minute can fire. Chunked lookahead selects the next wake.
    // Operator and clock changes are checked again in the write transaction.
    let (work, mut rule, consider, mut cursor) = tokio::task::spawn_blocking(move || {
        let rule = Schedule::parse(&work.expression, &work.timezone)?;
        let consider = work.now > work.high && rule.matches(work.now)?;
        let cursor = Cursor::strictly_after(work.now.max(work.high))?;
        Ok::<_, crate::occurrence::Error>((work, rule, consider, cursor))
    })
    .await
    .map_err(|_| ApiError::Internal)?
    .map_err(invalid_schedule)?;
    let (next, searched) = loop {
        let (owned, step) = tokio::task::spawn_blocking(move || {
            let step = rule.chunk(cursor);
            (rule, step)
        })
        .await
        .map_err(|_| ApiError::Internal)?;
        rule = owned;
        match step.map_err(invalid_schedule)? {
            Search::Found(minute) => break (Some(minute), minute - 1),
            Search::HorizonReached(last) => break (None, last),
            Search::Pending(pending) => cursor = pending,
        }
    };
    let stopped = app.stopped.clone();
    app.db(move |db| {
        if stopped.is_stopped() {
            return Ok(false);
        }
        db.commit_timer(work, utc_minute()?, consider, next, searched)
    })
    .await
}
