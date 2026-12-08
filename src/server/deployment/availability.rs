//! A single declaration and launch budget per authenticated deployment runner.
use super::*;
use crate::store::{
    agent_work::{Availability, GlobalRanking, RankedOffer},
    runner_registry::Credential,
};
use shunt::runner_declaration::{Rejected, RunnerConnection};
use std::collections::BTreeSet;

pub(super) struct Session {
    connection: RunnerConnection,
    pub(super) credential_generation: i64,
}

fn valid_session(session: &Session, runner: Credential, generation: Uuid) -> bool {
    !runner.retired
        && runner.generation == session.credential_generation
        && session
            .connection
            .revision()
            .is_some_and(|(active, _)| active == generation)
}

fn declaration_error(err: Rejected) -> Error {
    match err {
        Rejected::StaleGeneration | Rejected::InvalidSequence => {
            Error::Conflict("stale runner declaration")
        }
        Rejected::ChargedGroupChanged => Error::Conflict("capacity group still has a reservation"),
        _ => Error::Invalid("invalid runner declaration"),
    }
}

async fn declare(
    app: &Deployment,
    key: String,
    generation: Option<Uuid>,
    declaration: Declaration,
) -> Result<(Uuid, Uuid), ApiError> {
    let instances = app.instances.clone();
    let sessions = app.sessions.clone();
    let report = declaration.backoff_seconds();
    let clock = app.backoff_clock;
    app.registry(move |db, keys| {
        let runner = db.authenticate_runner(keys, &key)?;
        if runner.retired {
            return Err(Error::Unauthorized);
        }
        if !declaration.has_profiles() && declaration.enabled_agents().is_none() {
            return Err(Error::Invalid(
                "deployment runners require instance-qualified agent scopes",
            ));
        }
        if declaration
            .enabled_agents()
            .is_some_and(|scopes| scopes.iter().any(|s| s.instance_id.is_none()))
        {
            return Err(Error::Invalid("expected an instance-qualified agent scope"));
        }
        let declared_instances = declaration
            .instance_ids()
            .map(|id| {
                id.parse::<Id>()
                    .map_err(|_| Error::Invalid("expected an instance-qualified agent scope"))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        let mut sessions = sessions.lock().map_err(|_| Error::InvalidActivity)?;
        let prior = sessions.get(&runner.runner);
        let reservations = db.runner_reservations(runner.runner)?;
        let charges: Vec<_> = reservations.iter().map(|r| r.charge()).collect();
        let (connection, generation) = if let Some(generation) = generation {
            let prior = prior
                .filter(|s| valid_session(s, runner, generation))
                .ok_or(Error::Conflict("stale runner declaration"))?;
            let mut connection = prior.connection.clone();
            connection
                .replace(generation, declaration, &charges)
                .map_err(declaration_error)?;
            (connection, generation)
        } else {
            let mut connection = RunnerConnection::default();
            let generation = connection
                .open(declaration, &charges)
                .map_err(declaration_error)?;
            (connection, generation)
        };
        // The registry serializes declaration, reserve and management. Lock
        // the complete affected store set before publication so admission
        // observes either all old projections or all new projections.
        let mut affected = declared_instances.clone();
        if let Some(declaration) = prior.and_then(|prior| prior.connection.declaration()) {
            affected.extend(
                declaration
                    .instance_ids()
                    .filter_map(|id| id.parse::<Id>().ok()),
            );
        }
        let mut updates = Vec::new();
        for id in affected {
            let (app, _) = instances.get(&id).ok_or(Error::Unauthorized)?;
            let mut store = app.store.lock().map_err(|_| Error::InvalidActivity)?;
            let projection = connection.for_instance(id.as_str());
            if let Some(projection) = &projection {
                store.prepare_deployment_runner(runner, projection)?;
            }
            updates.push((app, store, projection));
        }
        let capabilities_changed = prior
            .and_then(|s| s.connection.declaration())
            .zip(connection.declaration())
            .is_some_and(|(old, new)| !old.same_advertised_capabilities(new));
        db.note_runner_connected(runner, capabilities_changed, report, clock.now())?;
        for (app, mut store, projection) in updates {
            store.project_deployment_runner(runner.runner, projection);
            app.wake.send_replace(());
        }
        sessions.insert(
            runner.runner,
            Session {
                connection,
                credential_generation: runner.generation,
            },
        );
        Ok((runner.runner, generation))
    })
    .await
}

struct StreamGuard(Deployment, Uuid, Uuid);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let (app, runner, generation) = (self.0.clone(), self.1, self.2);
        tokio::spawn(async move {
            let sessions = app.sessions.clone();
            let instances = app.instances.clone();
            let result = app
                .registry(move |db, _| {
                    let mut sessions = sessions.lock().map_err(|_| Error::InvalidActivity)?;
                    if sessions
                        .get(&runner)
                        .and_then(|s| s.connection.revision())
                        .is_some_and(|(active, _)| active == generation)
                    {
                        clear_projections(&instances, runner)?;
                        sessions.remove(&runner);
                        db.note_runner_disconnected(runner)?;
                    }
                    Ok(())
                })
                .await;
            if result.is_err() {
                eprintln!("could not clear deployment runner session");
            }
        });
    }
}

pub(super) fn clear_projections(
    instances: &BTreeMap<Id, (App, Router)>,
    runner: Uuid,
) -> Result<(), Error> {
    for (app, _) in instances.values() {
        let mut store = app.store.lock().map_err(|_| Error::InvalidActivity)?;
        store.project_deployment_runner(runner, None);
        app.wake.send_replace(());
    }
    Ok(())
}

fn best_offer(
    instances: &BTreeMap<Id, (App, Router)>,
    session: &Session,
    runner: Uuid,
    generation: Uuid,
) -> Result<Option<(Id, RankedOffer)>, Error> {
    let ids = session
        .connection
        .declaration()
        .into_iter()
        .flat_map(Declaration::instance_ids)
        .filter_map(|id| id.parse::<Id>().ok())
        .collect::<BTreeSet<_>>();
    let mut best: Option<(Id, RankedOffer)> = None;
    for id in ids {
        let (app, _) = instances.get(&id).ok_or(Error::InvalidActivity)?;
        let store = app.store.lock().map_err(|_| Error::InvalidActivity)?;
        match store.ranked_availability_for(runner, generation) {
            Ok(Some(offer)) if best.as_ref().is_none_or(|(_, old)| offer.rank < old.rank) => {
                best = Some((id, offer));
            }
            // A grant withdrawn in one instance does not stop sibling pickup.
            Ok(_) | Err(Error::Unauthorized) => (),
            Err(err) => return Err(err),
        }
    }
    Ok(best)
}

async fn next(
    deployment: &Deployment,
    key: String,
    generation: Uuid,
) -> Result<Option<Option<Availability>>, ApiError> {
    let sessions = deployment.sessions.clone();
    let instances = deployment.instances.clone();
    let clock = deployment.backoff_clock;
    deployment
        .registry(move |db, keys| {
            let runner = db.authenticate_runner(keys, &key)?;
            let sessions = sessions.lock().map_err(|_| Error::InvalidActivity)?;
            let Some(s) = sessions
                .get(&runner.runner)
                .filter(|s| valid_session(s, runner, generation))
            else {
                return Ok(None);
            };
            if db.observe_runner_backoff(runner.runner, clock.now())? {
                return Ok(Some(None));
            }
            Ok(Some(
                best_offer(&instances, s, runner.runner, generation)?.map(|(id, offer)| {
                    let mut available = offer.available;
                    available.instance_id = Some(id.to_string());
                    available
                }),
            ))
        })
        .await
}

pub(super) async fn open(
    State(app): State<Deployment>,
    headers: HeaderMap,
    Json(declaration): Json<Declaration>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let (runner, generation) = declare(&app, key.clone(), None, declaration).await?;
    let guard = StreamGuard(app.clone(), runner, generation);
    let stopped = app
        .instances
        .values()
        .next()
        .ok_or(ApiError::Internal)?
        .0
        .stopped
        .clone();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        yield Ok(Event::default().comment("connected"));
        loop {
            tick.tick().await;
            match next(&app, key.clone(), generation).await {
                Ok(None) => {
                    yield Ok(Event::default().comment("superseded"));
                    break;
                },
                Ok(Some(Some(offer))) => yield Event::default().json_data(offer).map_err(std::io::Error::other),
                Ok(Some(None)) => (),
                Err(_) => { yield Err(std::io::Error::other("availability unavailable")); break; }
            }
        }
    };
    let mut response = Sse::new(stream.take_until(stopped.wait()))
        .keep_alive(KeepAlive::default())
        .into_response();
    response.headers_mut().insert(
        "shunt-runner-generation",
        generation.to_string().parse().unwrap(),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

pub(super) async fn replace(
    State(app): State<Deployment>,
    Path(generation): Path<Uuid>,
    headers: HeaderMap,
    Json(declaration): Json<Declaration>,
) -> Result<StatusCode, ApiError> {
    declare(&app, bearer(&headers)?, Some(generation), declaration).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn reserve(
    State(app): State<Deployment>,
    headers: HeaderMap,
    Json(mut body): Json<Register>,
) -> Result<Json<Assignment>, ApiError> {
    let bearer = bearer(&headers)?;
    let id: Id = body
        .available
        .instance_id
        .take()
        .and_then(|id| id.parse().ok())
        .ok_or(ApiError::Domain(Error::Invalid(
            "expected an instance-qualified offer",
        )))?;
    let instances = app.instances.clone();
    let sessions = app.sessions.clone();
    Ok(Json(
        app.registry(move |db, keys| {
            let runner = db.authenticate_runner(keys, &bearer)?;
            let sessions = sessions.lock().map_err(|_| Error::InvalidActivity)?;
            let session = sessions
                .get(&runner.runner)
                .filter(|s| valid_session(s, runner, body.available.generation))
                .ok_or(Error::CapabilityUnavailable)?;
            if session.connection.for_instance(id.as_str()).is_none() {
                return Err(Error::CapabilityUnavailable);
            }
            let expected_rank = match db.launch_instance(runner.runner, body.request)? {
                Some(previous) if previous != id => {
                    return Err(Error::Conflict(
                        "launch request changed or is no longer live",
                    ));
                }
                // Exact replay stays with the original instance and durable receipt.
                Some(_) => GlobalRanking::Local,
                None => match best_offer(
                    &instances,
                    session,
                    runner.runner,
                    body.available.generation,
                )? {
                    Some((winner, _)) if winner != id => return Err(Error::OfferProjectChanged),
                    Some((_, winner)) => GlobalRanking::Winner(winner.rank),
                    None => GlobalRanking::NoOffer,
                },
            };
            let (app, _) = instances.get(&id).ok_or(Error::Unauthorized)?;
            if app.stopped.is_stopped() {
                return Err(Error::Conflict("server is stopping"));
            }
            let mut store = app.store.lock().map_err(|_| Error::InvalidActivity)?;
            let result = store.register_ranked_available(&bearer, body, expected_rank)?;
            app.wake.send_replace(());
            Ok(result)
        })
        .await?,
    ))
}
