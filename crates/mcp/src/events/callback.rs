use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Url, redirect};
use ring::hmac;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use uuid::Uuid;

const MAX_URL: usize = 2048;
const MAX_ECHO: usize = 1024;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn origin(raw: &str) -> Result<String> {
    let url = parse_url(raw)?;
    ensure!(
        url.path() == "/" && url.query().is_none(),
        "expected a callback origin, not a path"
    );
    Ok(url.origin().ascii_serialization())
}

pub(super) fn destination(raw: &str, permitted: &str) -> Result<Url> {
    let url = parse_url(raw)?;
    ensure!(
        url.origin().ascii_serialization() == permitted,
        "callback origin not permitted"
    );
    Ok(url)
}

fn parse_url(raw: &str) -> Result<Url> {
    ensure!(
        raw.len() <= MAX_URL && !raw.bytes().any(|b| b <= 32 || b == 127 || b == b'\\'),
        "invalid callback URL"
    );
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid callback URL"))?;
    let host = url
        .domain()
        .ok_or_else(|| anyhow::anyhow!("expected a public callback hostname"))?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "invalid callback URL"
    );
    ensure!(
        host.contains('.')
            && !host.ends_with('.')
            && !host.ends_with(".localhost")
            && !host.ends_with(".local"),
        "expected a public callback hostname"
    );
    Ok(url)
}

pub(super) fn key(raw: &str) -> Result<Vec<u8>> {
    let encoded = raw
        .strip_prefix("whsec_")
        .filter(|s| s.len() <= 88)
        .ok_or_else(|| anyhow::anyhow!("invalid webhook signing secret"))?;
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| anyhow::anyhow!("invalid webhook signing secret"))?;
    ensure!(
        (24..=64).contains(&bytes.len()),
        "invalid webhook signing secret"
    );
    Ok(bytes)
}

// Exact bytes are shared between the signature and the HTTP request; nothing reads
// or reparses the event JSON between signing and sending.
pub(super) struct Post {
    pub id: String,
    pub subscription: String,
    pub timestamp: i64,
    pub signature: String,
    pub body: Vec<u8>,
    pub verify: bool,
}

impl Post {
    pub fn signed(
        id: String,
        subscription: &str,
        now_ms: i64,
        body: Vec<u8>,
        key: &[u8],
        previous: Option<&[u8]>,
        verify: bool,
    ) -> Self {
        let timestamp = now_ms.div_euclid(1000);
        let prefix = format!("{id}.{timestamp}.");
        let sign = |secret: &[u8]| {
            let mut mac = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, secret));
            mac.update(prefix.as_bytes());
            mac.update(&body);
            format!("v1,{}", STANDARD.encode(mac.sign().as_ref()))
        };
        let mut signature = sign(key);
        if let Some(old) = previous {
            signature.push(' ');
            signature.push_str(&sign(old));
        }
        Self {
            id,
            subscription: subscription.to_owned(),
            timestamp,
            signature,
            body,
            verify,
        }
    }
}

pub(super) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}
pub(super) trait Receiver: Send + Sync {
    fn post(
        &self,
        url: &Url,
        post: Post,
    ) -> impl Future<Output = Result<Response, super::CallbackError>> + Send;
}

pub(super) struct Https;
use super::CallbackError as Failure;

impl Receiver for Https {
    async fn post(&self, url: &Url, post: Post) -> Result<Response, Failure> {
        tokio::time::timeout(NETWORK_TIMEOUT, async {
            let host = url.domain().ok_or(Failure::destination())?;
            let port = url.port_or_known_default().ok_or(Failure::destination())?;
            let ips = tokio::net::lookup_host((host, port))
                .await
                .map_err(|_| Failure::unavailable())?;
            let ips = pins(ips)?;
            // Exact DNS overrides apply to this single hostname. Keep TLS SNI and
            // certificate verification on the original URL, not the resolved IP.
            let client = Client::builder()
                .no_proxy()
                .https_only(true)
                // Keep the callback trust store independent of workspace features.
                .tls_built_in_root_certs(false)
                .tls_built_in_webpki_certs(true)
                .redirect(redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(NETWORK_TIMEOUT)
                .resolve_to_addrs(host, &ips)
                .build()
                .map_err(|_| Failure::unavailable())?;
            let mut response = client
                .post(url.clone())
                .header("Content-Type", "application/json")
                .header("webhook-id", post.id)
                .header("webhook-timestamp", post.timestamp.to_string())
                .header("webhook-signature", post.signature)
                .header("X-MCP-Subscription-Id", post.subscription)
                .body(post.body)
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        Failure::timeout()
                    } else {
                        Failure::unavailable()
                    }
                })?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            if post.verify && (200..300).contains(&status) {
                while let Some(chunk) =
                    response.chunk().await.map_err(|_| Failure::unavailable())?
                {
                    if body.len() + chunk.len() > MAX_ECHO {
                        return Err(Failure::challenge());
                    }
                    body.extend_from_slice(&chunk);
                }
            }
            Ok(Response { status, body })
        })
        .await
        .unwrap_or_else(|_| Err(Failure::timeout()))
    }
}

fn pins(ips: impl Iterator<Item = SocketAddr>) -> Result<Vec<SocketAddr>, Failure> {
    let mut pins = Vec::new();
    for ip in ips {
        if !public(ip.ip()) || pins.len() >= 64 {
            return Err(Failure::destination());
        }
        pins.push(ip);
    }
    if pins.is_empty() {
        return Err(Failure::unavailable());
    }
    Ok(pins)
}

fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(matches!(a, 0 | 10 | 127 | 224..=255)
                || (a == 100 && (64..128).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192
                    && (b == 168 || (b == 0 && matches!(c, 0 | 2)) || (b == 88 && c == 99)))
                || (a == 198 && (matches!(b, 18 | 19) || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (a & 0xe000) == 0x2000
                && !(a == 0x2001 && (b <= 0x01ff || b == 0x0db8))
                && a != 0x2002
                && !(a == 0x3fff && b <= 0x0fff)
        }
    }
}

pub(super) async fn verify(
    receiver: &impl Receiver,
    url: &Url,
    id: &str,
    key: &[u8],
    now: i64,
) -> Result<(), Failure> {
    let challenge = Uuid::new_v4().to_string();
    let body = serde_json::to_vec(&json!({"type":"verification","challenge":challenge}))
        .expect("JSON value");
    let message = Post::signed(
        format!("verify_{}", Uuid::new_v4()),
        id,
        now,
        body,
        key,
        None,
        true,
    );
    let response = receiver.post(url, message).await?;
    let echoed: Value = serde_json::from_slice(&response.body).map_err(|_| Failure::challenge())?;
    let echoed = echoed
        .get("challenge")
        .and_then(Value::as_str)
        .ok_or(Failure::challenge())?;
    // ring verifies the fixed-length HMAC tags in constant time, including on a
    // wrong echo. The key is already specific to this subscription.
    let comparator = hmac::Key::new(hmac::HMAC_SHA256, key);
    if !(200..300).contains(&response.status)
        || hmac::verify(
            &comparator,
            echoed.as_bytes(),
            hmac::sign(&comparator, challenge.as_bytes()).as_ref(),
        )
        .is_err()
    {
        return Err(Failure::challenge());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn callback_origin_and_connect_addresses_are_fail_closed() {
        let trusted = origin("https://receiver.example/").unwrap();
        assert!(destination("https://receiver.example/events?subscription=x", &trusted).is_ok());
        for bad in [
            "http://receiver.example/",
            "https://other.example/",
            "https://user@receiver.example/",
            "https://receiver.example/#token",
            "https://receiver.example:444/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://x.localhost/",
        ] {
            assert!(destination(bad, &trusted).is_err(), "{bad}");
        }
        for ip in [
            "10.0.0.1",
            "127.0.0.1",
            "100.64.0.1",
            "192.0.2.42",
            "224.0.0.1",
            "198.19.1.1",
            "169.254.1.1",
            "192.168.3.4",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::2",
            "fd13::3",
            "2001:db8::1",
            "64:ff9b::1",
            "3fff::4",
            "2002::a00:1",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
        let remote: SocketAddr = "8.8.8.8:443".parse().unwrap();
        assert_eq!(pins([remote].into_iter()).unwrap(), vec![remote]);
        assert!(pins([remote, "127.0.0.1:443".parse().unwrap()].into_iter()).is_err());
        assert!(pins([].into_iter()).is_err());
    }
}
