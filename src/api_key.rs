use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};

use crate::credentials::{self, Setting};

pub(crate) const ENV: &str = "SHUNT_API_KEY";
pub(crate) const EXTERNAL_PREFIX: &str = "sk-she-";
pub(crate) const RUN_PREFIX: &str = "sk-shr-";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Owner,
    Integration,
    Runner,
    Run,
}

impl Kind {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Self::Owner => "sk-shu-",
            Self::Integration => EXTERNAL_PREFIX,
            Self::Runner => crate::runner_registration::PREFIX,
            Self::Run => RUN_PREFIX,
        }
    }

    pub(crate) fn of(key: &str) -> Option<Self> {
        if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return None;
        }
        [Self::Owner, Self::Integration, Self::Runner, Self::Run]
            .into_iter()
            .find(|kind| {
                key.strip_prefix(kind.prefix())
                    .is_some_and(|payload| !payload.is_empty())
            })
    }

    pub(crate) fn from_env() -> Option<Self> {
        configured()
            .ok()
            .flatten()?
            .value
            .to_str()
            .and_then(Self::of)
    }
}

// A command must select its request path and authenticate it with the same
// credential, even if a mounted secret is replaced between those operations.
pub(crate) fn configured() -> Result<Option<&'static Setting>> {
    static KEY: LazyLock<Result<Option<Setting>>> =
        LazyLock::new(|| credentials::get(ENV, "SHUNT_API_KEY_FILE"));
    KEY.as_ref()
        .map(Option::as_ref)
        .map_err(|error| anyhow::anyhow!("{error:#}"))
}

pub(crate) fn read() -> Result<String> {
    let setting = configured()?.context("configure SHUNT_API_KEY or SHUNT_API_KEY_FILE")?;
    let key = setting
        .value
        .to_str()
        .context("SHUNT_API_KEY must be a typed bearer")?;
    ensure!(Kind::of(key).is_some(), "{ENV} must be a typed bearer");
    Ok(key.to_owned())
}
