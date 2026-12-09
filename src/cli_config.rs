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
            anyhow!("invalid API origin from {source}. Expected an HTTP or HTTPS origin.")
        })?;
        let report = ConfigReport {
            server: Server { origin, source },
            key: {
                let name = crate::api_key::ENV;
                let setting = crate::api_key::configured()?;
                KeySetting {
                    name,
                    present: setting.is_some(),
                    source: setting.map(|s| s.source),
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
            match report.key.source {
                Some(source) => println!("{} set ({source})", report.key.name),
                None => println!("{} unset", report.key.name),
            }
        }
        Ok(())
    }
}
