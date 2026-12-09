use anyhow::{Result, ensure};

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
        std::env::var(ENV).ok().as_deref().and_then(Self::of)
    }
}

pub(crate) fn read() -> Result<String> {
    let key = match std::env::var(ENV) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => anyhow::bail!("configure {ENV} in the environment"),
        Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{ENV} must be a typed bearer"),
    };
    ensure!(Kind::of(&key).is_some(), "{ENV} must be a typed bearer");
    Ok(key)
}
