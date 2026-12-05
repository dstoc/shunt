use anyhow::{Result, anyhow};
use serde::Serialize;

#[derive(clap::Args)]
pub(crate) struct Options {
    /// Print the settings as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct ConfigReport {
    server: Server,
    key: KeySetting,
}

#[derive(Serialize, ts_rs::TS)]
struct Server {
    origin: String,
    source: &'static str,
}

#[derive(Serialize, ts_rs::TS)]
struct KeySetting {
    name: &'static str,
    present: bool,
    source: Option<&'static str>,
    kind: Option<crate::api_key::Kind>,
}

impl Options {
    pub(crate) fn run(self, endpoint: &str, source: &'static str) -> Result<()> {
        let origin = crate::client::canonical_origin(endpoint).map_err(|_| {
            anyhow!("invalid API origin from {source}. Expected a loopback HTTP origin.")
        })?;
        let report = ConfigReport {
            server: Server { origin, source },
            key: {
                let name = crate::api_key::ENV;
                let present = std::env::var_os(name).is_some();
                KeySetting {
                    name,
                    present,
                    source: present.then_some("environment"),
                    kind: crate::api_key::Kind::from_env(),
                }
            },
        };
        if self.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "API origin {} ({})",
                report.server.origin, report.server.source
            );
            let status = if report.key.present {
                "set (environment)"
            } else {
                "unset"
            };
            println!("{} {status}", report.key.name);
        }
        Ok(())
    }
}
