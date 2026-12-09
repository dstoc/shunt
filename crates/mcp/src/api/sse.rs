//! Bounded first-frame reader; dropping the response releases the stream slot.
use anyhow::{Result, bail, ensure};
use reqwest::{Response, header::CONTENT_TYPE};
pub(super) use shunt_api::sse::{Frame, Reader};
pub(super) async fn first_frame(mut response: Response) -> Result<Frame> {
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream")),
        "Shunt queue did not return an event stream"
    );
    let mut reader = Reader::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("could not read Shunt queue stream"))?
    {
        if let Some(snapshot) = reader.push(&chunk)? {
            return Ok(snapshot);
        }
    }
    bail!("Shunt queue closed before returning a complete snapshot")
}
