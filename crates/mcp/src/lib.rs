//! A private, single-instance Shunt MCP adapter. All issue operations use the Shunt API.
mod api;
mod events;
mod transport;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    fmt,
    io::{self, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

// Best effort: a closed log pipe must not stop the HTTP adapter.
fn activity(message: fmt::Arguments<'_>) {
    let _ = writeln!(io::stdout().lock(), "Shunt MCP {message}");
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub state_file: PathBuf,
    pub callback_origin: String,
}
pub async fn serve(config: Config, server: &str, instance: &str, key: String) -> Result<()> {
    ensure!(
        config.listen.ip().is_loopback(),
        "MCP must listen on a numeric loopback address"
    );
    ensure!(
        config.state_file.is_absolute(),
        "MCP state_file must be an absolute path"
    );
    let api = api::Api::new(server, instance, key)?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let address = listener.local_addr()?;
    let events = Arc::new(events::Events::open(
        &config.state_file,
        &config.callback_origin,
        api.clone(),
    )?);
    let app = transport::router(address, api, Arc::clone(&events));
    activity(format_args!("listening on http://{address}/mcp"));
    let source = Arc::clone(&events);
    let ingestion = async move {
        loop {
            source.ingest().await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let dispatcher = async move {
        loop {
            events.pump().await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result=axum::serve(listener,app).into_future()=>{result?;Ok(())}
        result=ingestion=>{result.map_err(|_| anyhow::anyhow!("MCP event source stopped"))}
        result=dispatcher=>{result.map_err(|_| anyhow::anyhow!("MCP event dispatcher stopped"))}
    }
}
