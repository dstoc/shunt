//! In-memory cooldowns for profiles whose executor failed before its first claim.
use super::*;

#[derive(Clone, Default)]
pub(crate) struct ProfileState(std::sync::Arc<std::sync::Mutex<ProfileBackoffs>>);

#[derive(Default)]
pub(super) struct ProfileBackoffs(BTreeMap<Uuid, BTreeMap<String, Failure>>);

struct Failure {
    count: u8,
    until: i64,
}

impl Store {
    pub(crate) fn set_profile_backoff_state(&mut self, state: ProfileState) {
        self.profile_backoff = state;
    }
}

impl ProfileState {
    // Take this lock before starting a SQLite transaction if the operation will
    // reserve a run, report a failure or commit a claim. Holding it through commit
    // fences dispatch across instances without recording uncommitted failures.
    pub(super) fn lock(&self) -> Result<std::sync::MutexGuard<'_, ProfileBackoffs>> {
        self.0.lock().map_err(|_| Error::InvalidActivity)
    }
}

impl ProfileBackoffs {
    pub(super) fn active(&self, runner: Uuid, now: i64) -> Vec<(&str, i64)> {
        self.0
            .get(&runner)
            .into_iter()
            .flatten()
            .filter(|(_, f)| f.until > now)
            .map(|(profile, f)| (profile.as_str(), f.until))
            .collect()
    }

    /// After cooldown, an existing reservation is the single recovery probe.
    pub(super) fn available(
        &self,
        runner: Uuid,
        profile: &str,
        charges: &[shunt::runner_declaration::Charge<'_>],
        now: i64,
    ) -> bool {
        self.0
            .get(&runner)
            .and_then(|profiles| profiles.get(profile))
            .is_none_or(|f| f.until <= now && !charges.iter().any(|charge| charge.group == profile))
    }

    pub(super) fn fail(&mut self, runner: Uuid, profile: String, now: i64) {
        let failure = self
            .0
            .entry(runner)
            .or_default()
            .entry(profile)
            .or_insert(Failure { count: 0, until: 0 });
        let delay = (30_i64 << failure.count).min(300);
        failure.count = failure.count.saturating_add(1).min(5);
        failure.until = failure.until.max(now.saturating_add(delay));
    }

    pub(super) fn clear(&mut self, runner: Uuid, profile: &str) {
        if let Some(profiles) = self.0.get_mut(&runner) {
            profiles.remove(profile);
            if profiles.is_empty() {
                self.0.remove(&runner);
            }
        }
    }
}

pub(super) fn run_profile(db: &Connection, run: &str) -> Result<(Uuid, String)> {
    let (runner, profile): (String, String) = db.query_row(
        "SELECT runner,capacity_group FROM runs WHERE id=?",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((parse_id(&runner)?, profile))
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use shunt::{
        routing::ModelEffort,
        runner_declaration::{Charge, ReservationState},
    };

    #[test]
    fn profile_cooldown_is_shared_for_the_server_lifetime_and_probes_once() -> anyhow::Result<()> {
        let first = ProfileState::default();
        let sibling = first.clone();
        let runner = Uuid::new_v4();
        let other = Uuid::new_v4();
        first.lock()?.fail(runner, "codex".into(), 100);
        let state = sibling.lock()?;
        assert!(!state.available(runner, "codex", &[], 129));
        assert!(state.available(runner, "other", &[], 129));
        assert!(state.available(other, "codex", &[], 129));
        assert!(state.available(runner, "codex", &[], 130));
        let probe = Charge {
            group: "codex",
            pair: ModelEffort {
                model: "local-command",
                effort: "fixed",
            },
            state: ReservationState::Pending,
        };
        assert!(!state.available(runner, "codex", &[probe], 130));
        assert!(
            ProfileState::default()
                .lock()?
                .available(runner, "codex", &[], 129)
        );
        Ok(())
    }
}
