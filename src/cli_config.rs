use anyhow::{Result, anyhow};
use clap::parser::ValueSource;
use serde::Serialize;

#[derive(clap::Args)]
pub(crate) struct Options {
    /// Print the settings as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Report {
    server: Server,
    keys: [KeySetting; 4],
}

#[derive(Serialize)]
struct Server {
    origin: String,
    source: &'static str,
}

#[derive(Serialize)]
struct KeySetting {
    name: &'static str,
    present: bool,
    source: Option<&'static str>,
}

impl Options {
    pub(crate) fn run(self, endpoint: &str, source: Option<ValueSource>) -> Result<()> {
        let source = match source {
            Some(ValueSource::CommandLine) => "--server",
            Some(ValueSource::EnvVariable) => "SHUNT_SERVER",
            _ => "default",
        };
        let origin = crate::client::canonical_origin(endpoint).map_err(|_| {
            anyhow!("invalid API origin from {source}. Expected a loopback HTTP origin.")
        })?;
        let report = Report {
            server: Server { origin, source },
            keys: [
                "SHUNT_USER_KEY",
                "SHUNT_EXTERNAL_KEY",
                "SHUNT_RUN_KEY",
                "SHUNT_RUNNER_KEY",
            ]
            .map(|name| {
                let present = std::env::var_os(name).is_some();
                KeySetting {
                    name,
                    present,
                    source: present.then_some("environment"),
                }
            }),
        };
        if self.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "API origin {} ({})",
                report.server.origin, report.server.source
            );
            for key in report.keys {
                let status = if key.present {
                    "set (environment)"
                } else {
                    "unset"
                };
                println!("{} {status}", key.name);
            }
        }
        Ok(())
    }
}
