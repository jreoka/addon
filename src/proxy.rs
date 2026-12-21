//! Signed, expiring playback capabilities and a streaming HLS/HTTP proxy.
//!
//! The engine never hands a client a provider URL directly. A capability is an
//! HMAC-authenticated URL profile that is only minted after the resolver has
//! validated an upstream stream. Child playlists, keys, init maps and segments
//! are re-signed during playlist rewriting. No user-supplied URL is ever
//! fetched, and every network destination (including redirects) must resolve
//! to a public IP address.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use async_stream::stream;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{
        header::{
            ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
            LAST_MODIFIED, RANGE,
        },
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    response::Response,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use reqwest::{
    header::{LOCATION, REFERER},
    redirect::Policy,
    Response as UpstreamResponse, Url,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    hls::{self, ResourceHint},
    server::AppState,
    types::Agent,
};

type HmacSha256 = Hmac<Sha256>;

pub const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MOVY_UA: &str = "okhttp/4.12.0";
const VIDZEE_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const CINEJOY_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";
const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_WRAPPED_SEGMENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 6;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The shared outbound HTTP client. Redirects are followed manually so every
/// hop can be checked against the public-network policy.
pub fn outbound_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .redirect(Policy::none())
        .pool_max_idle_per_host(12)
        .build()
        .context("could not build the outbound HTTP client")
}

/// Attach the small set of request headers a provider expects.
pub fn with_upstream_headers(
    builder: reqwest::RequestBuilder,
    agent: Agent,
    referer: Option<&str>,
) -> reqwest::RequestBuilder {
    let builder = match agent {
        Agent::Chrome => builder.header(reqwest::header::USER_AGENT, CHROME_UA),
        Agent::Movy => builder
            .header(reqwest::header::USER_AGENT, MOVY_UA)
            .header(reqwest::header::ORIGIN, "https://www.movy.sx"),
        Agent::VidZee => builder
            .header(reqwest::header::USER_AGENT, VIDZEE_UA)
            .header(reqwest::header::ORIGIN, "https://player.vidzee.wtf"),
        Agent::Cinejoy => builder
            .header(reqwest::header::USER_AGENT, CINEJOY_UA)
            .header(reqwest::header::ORIGIN, "https://cinejoy.pk"),
        Agent::MiruroSun => builder
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ORIGIN, "https://ultracloud.cc"),
        Agent::VidFast => builder
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ORIGIN, "https://vidfast.pro"),
        Agent::AutoEmbed => builder
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ORIGIN, "https://player.autoembed.cc"),
        Agent::RiveStream => builder
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ORIGIN, "https://rivestream.org"),
        Agent::AllAnime => builder
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ORIGIN, "https://allanime.to"),
    };
    match referer {
        Some(referer) => builder.header(REFERER, referer),
        None => builder,
    }
}

/// Headers a native player must attach to raw upstream requests when Play is
/// running in `direct` mode. Castle needs none; VixSrc (universal) does not
/// consult this list. These are also returned in `behaviorHints.proxyHeaders`.
pub fn direct_request_headers(agent: Agent, referer: Option<&str>) -> Vec<(String, String)> {
    match agent {
        Agent::Movy => vec![
            ("User-Agent".into(), MOVY_UA.into()),
            ("Referer".into(), "https://www.movy.sx/".into()),
            ("Origin".into(), "https://www.movy.sx".into()),
        ],
        Agent::VidZee => vec![
            ("User-Agent".into(), VIDZEE_UA.into()),
            ("Referer".into(), "https://player.vidzee.wtf/".into()),
            ("Origin".into(), "https://player.vidzee.wtf".into()),
        ],
        Agent::Cinejoy => vec![
            ("User-Agent".into(), CINEJOY_UA.into()),
            ("Referer".into(), "https://cinejoy.pk/".into()),
            ("Origin".into(), "https://cinejoy.pk".into()),
        ],
        Agent::MiruroSun => vec![
            ("User-Agent".into(), CHROME_UA.into()),
            ("Referer".into(), "https://ultracloud.cc/".into()),
            ("Origin".into(), "https://ultracloud.cc".into()),
        ],
        Agent::VidFast => vec![
            ("User-Agent".into(), CHROME_UA.into()),
            ("Referer".into(), "https://vidfast.pro/".into()),
            ("Origin".into(), "https://vidfast.pro".into()),
        ],
        Agent::AutoEmbed => vec![
            ("User-Agent".into(), CHROME_UA.into()),
            ("Referer".into(), "https://player.autoembed.cc/".into()),
            ("Origin".into(), "https://player.autoembed.cc".into()),
        ],
        Agent::RiveStream => vec![
            ("User-Agent".into(), CHROME_UA.into()),
            ("Referer".into(), "https://rivestream.org/".into()),
            ("Origin".into(), "https://rivestream.org".into()),
        ],
        Agent::AllAnime => vec![
            ("User-Agent".into(), CHROME_UA.into()),
            ("Referer".into(), "https://allanime.to/".into()),
            ("Origin".into(), "https://allanime.to".into()),
        ],
        Agent::Chrome => match referer {
            Some(referer) => vec![
                ("User-Agent".into(), CHROME_UA.into()),
                ("Referer".into(), referer.into()),
            ],
            None => Vec::new(),
        },
    }
}

#[derive(Clone)]
pub struct TokenCodec {
    key: Arc<Vec<u8>>,
    ttl_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// Absolute, already validated upstream URL.
    #[serde(rename = "u")]
    pub url: String,
    /// Request-header profile required by the upstream media host.
    #[serde(rename = "a")]
    pub agent: Agent,
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    /// Unix expiry time.
    #[serde(rename = "e")]
    pub expires: u64,
}

impl TokenCodec {
    pub fn new(secret: &[u8], ttl_secs: u64) -> Self {
        Self {
            key: Arc::new(secret.to_vec()),
            ttl_secs,
        }
    }

    fn mac(&self, message: &[u8]) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(message);
        mac
    }

    pub fn issue(
        &self,
        url: &str,
        agent: Agent,
        referer: Option<&str>,
        now: u64,
    ) -> Result<String> {
        let parsed = validate_url_syntax(url)?;
        if let Some(host) = parsed.host() {
            match host {
                url::Host::Ipv4(ip) if !is_public_v4(ip) => {
                    bail!("cannot sign a private destination")
                }
                url::Host::Ipv6(ip) if !is_public_v6(ip) => {
                    bail!("cannot sign a private destination")
                }
                url::Host::Domain(domain)
                    if domain.eq_ignore_ascii_case("localhost")
                        || domain.to_ascii_lowercase().ends_with(".localhost")
                        || domain.to_ascii_lowercase().ends_with(".local")
                        || domain.eq_ignore_ascii_case("metadata.google.internal") =>
                {
                    bail!("cannot sign a local destination")
                }
                _ => {}
            }
        }
        let claims = Claims {
            url: url.to_owned(),
            agent,
            referer: referer.map(str::to_owned),
            expires: now.saturating_add(self.ttl_secs),
        };
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
        let signature =
            URL_SAFE_NO_PAD.encode(self.mac(payload.as_bytes()).finalize().into_bytes());
        Ok(format!("{payload}.{signature}"))
    }

    pub fn verify(&self, token: &str, now: u64) -> Result<Claims> {
        if token.len() > 12_000 {
            bail!("token too large");
        }
        let (payload, signature) = token
            .split_once('.')
            .ok_or_else(|| anyhow!("malformed token"))?;
        if signature.contains('.') {
            bail!("malformed token");
        }
        let sig = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| anyhow!("malformed signature"))?;
        self.mac(payload.as_bytes())
            .verify_slice(&sig)
            .map_err(|_| anyhow!("bad signature"))?;
        let raw = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| anyhow!("malformed payload"))?;
        let claims: Claims =
            serde_json::from_slice(&raw).map_err(|_| anyhow!("malformed claims"))?;
        if claims.expires <= now {
            bail!("expired token");
        }
        validate_url_syntax(&claims.url)?;
        if let Some(referer) = &claims.referer {
            let parsed = Url::parse(referer).map_err(|_| anyhow!("malformed referer"))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                bail!("malformed referer");
            }
        }
        Ok(claims)
    }
}

pub fn validate_url_syntax(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid upstream URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("only HTTP(S) upstream URLs are allowed");
    }
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        bail!("upstream URL must have a host and no credentials");
    }
    Ok(url)
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    // Globally routable unicast currently lives in 2000::/3. This also excludes
    // loopback, link-local, unique-local, multicast and IPv4-compatible forms.
    if (s[0] & 0xe000) != 0x2000 {
        return false;
    }
    // Documentation, benchmarking, ORCHID and Teredo transition ranges are not
    // reasonable targets for a media fetch.
    !(s[0] == 0x2001 && (s[1] == 0x0db8 || s[1] == 0x0002 || s[1] == 0x0010 || s[1] == 0x0000)
        || (s[0] == 0x2002))
}

/// Resolve a hostname and reject private, loopback, link-local and reserved
/// destinations. Also used before every redirect hop and before media fetches.
pub async fn validate_public_url(url: &Url) -> Result<()> {
    let host = url.host().context("upstream URL has no host")?;
    let port = url.port_or_known_default().unwrap_or(443);
    let ips: Vec<IpAddr> = match host {
        url::Host::Ipv4(ip) => vec![IpAddr::V4(ip)],
        url::Host::Ipv6(ip) => vec![IpAddr::V6(ip)],
        url::Host::Domain(domain) => {
            let lookup = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            .map_err(|_| anyhow!("DNS lookup timed out"))?
            .map_err(|_| anyhow!("DNS lookup failed"))?;
            lookup.map(|addr| addr.ip()).collect()
        }
    };
    if ips.is_empty() {
        bail!("hostname returned no addresses");
    }
    for ip in ips {
        if !is_public_ip(ip) {
            bail!("destination is not on the public internet");
        }
    }
    Ok(())
}

/// Follow a small number of redirects, validating each hop. `timeout` bounds
/// waiting for response headers, not the whole streamed body.
pub async fn fetch_follow(
    http: &reqwest::Client,
    method: Method,
    initial_url: &str,
    agent: Agent,
    referer: Option<&str>,
    range: Option<&str>,
    timeout: Duration,
) -> Result<(Url, UpstreamResponse)> {
    let mut url = validate_url_syntax(initial_url)?;
    for _hop in 0..=MAX_REDIRECTS {
        validate_public_url(&url).await?;
        let mut req =
            with_upstream_headers(http.request(method.clone(), url.clone()), agent, referer);
        if let Some(range) = range {
            req = req.header(RANGE, range);
        }
        let response = tokio::time::timeout(timeout, req.send())
            .await
            .map_err(|_| anyhow!("upstream timed out"))?
            .map_err(|_| anyhow!("upstream request failed"))?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            match location {
                Some(location) => {
                    url = url.join(&location).context("invalid upstream redirect")?;
                    if !matches!(url.scheme(), "http" | "https") {
                        bail!("redirect left HTTP(S)");
                    }
                    continue;
                }
                None => return Ok((url, response)),
            }
        }
        return Ok((url, response));
    }
    bail!("too many upstream redirects")
}

pub async fn read_limited(
    response: UpstreamResponse,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let fut = async {
        let mut body = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = body
            .chunk()
            .await
            .map_err(|_| anyhow!("upstream body read failed"))?
        {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                bail!("upstream response exceeded size limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<_, anyhow::Error>(bytes)
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| anyhow!("upstream body timed out"))?
}

fn resource_suffix(url: &Url, hint: ResourceHint, agent: Agent) -> &'static str {
    match hint {
        ResourceHint::Playlist => "stream.m3u8",
        ResourceHint::Key => "key.bin",
        ResourceHint::Media => {
            let filename = url.path().rsplit('/').next().unwrap_or("");
            let ext = filename
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase());
            match ext.as_deref() {
                Some("ts") => "segment.ts",
                Some("m4s") => "segment.m4s",
                Some("mp4") => "segment.mp4",
                Some("aac") => "segment.aac",
                Some("vtt") => "segment.vtt",
                Some("webm") => "segment.webm",
                Some("key") => "key.bin",
                // Cinejoy commonly serves fMP4 fragments behind .jpg/.png
                // names. VidZee and VidSrc wrap MPEG-TS behind other suffixes.
                _ if agent == Agent::Cinejoy => "segment.m4s",
                _ => "segment.ts",
            }
        }
    }
}

/// Extract the MPEG-TS payload from VidZee's PNG wrapper. It prefers the
/// custom `tsDa` chunk and falls back to scanning for three TS sync bytes 188
/// bytes apart, matching the public protocol implementation.
fn unwrap_png_ts(bytes: &[u8]) -> Option<Vec<u8>> {
    const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 16 || !bytes.starts_with(PNG_SIGNATURE) {
        return None;
    }
    let mut position = 8usize;
    while position + 8 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[position..position + 4].try_into().ok()?) as usize;
        let kind = &bytes[position + 4..position + 8];
        let start = position.checked_add(8)?;
        let end = start.checked_add(length)?;
        if end > bytes.len() {
            break;
        }
        if length > 0 {
            let starts_ts = bytes[start] == 0x47;
            let has_sync = start + 376 < bytes.len()
                && bytes[start + 188] == 0x47
                && bytes[start + 376] == 0x47;
            if kind == b"tsDa" || (starts_ts && has_sync) {
                return Some(bytes[start..end].to_vec());
            }
        }
        if kind == b"IEND" {
            break;
        }
        position = end.saturating_add(4);
    }
    let limit = bytes.len().saturating_sub(376).min(2048);
    for offset in 0..limit {
        if bytes[offset] == 0x47 && bytes[offset + 188] == 0x47 && bytes[offset + 376] == 0x47 {
            return Some(bytes[offset..].to_vec());
        }
    }
    None
}

fn add_cors(builder: axum::http::response::Builder) -> axum::http::response::Builder {
    builder
        .header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, HEAD, OPTIONS",
        )
        .header(
            axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Length, Content-Range, Accept-Ranges, Content-Type",
        )
}

fn plain_error(status: StatusCode, message: &'static str) -> Response {
    let builder = add_cors(Response::builder().status(status))
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(CACHE_CONTROL, "no-store");
    builder
        .body(Body::from(message))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn bytes_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn media_content_type(rest: &str, upstream: Option<&str>) -> &'static str {
    let lower = rest.to_ascii_lowercase();
    if lower.ends_with(".ts") {
        return "video/mp2t";
    }
    if lower.ends_with(".m4s") {
        return "video/iso.segment";
    }
    if lower.ends_with(".mp4") {
        return "video/mp4";
    }
    if lower.ends_with(".aac") {
        return "audio/aac";
    }
    if lower.ends_with(".vtt") {
        return "text/vtt; charset=utf-8";
    }
    if lower.ends_with(".webm") {
        return "video/webm";
    }
    if lower.ends_with(".key") {
        return "application/octet-stream";
    }
    match upstream {
        Some(ct) if ct.to_ascii_lowercase().starts_with("video/") => "video/mp4",
        Some(ct) if ct.to_ascii_lowercase().starts_with("audio/") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

pub async fn proxy_handler(
    State(state): State<AppState>,
    Path((token, rest)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let claims = match state.codec.verify(&token, now_secs()) {
        Ok(c) => c,
        Err(_) => return plain_error(StatusCode::FORBIDDEN, "Playback link expired or invalid"),
    };
    if !matches!(method, Method::GET | Method::HEAD) {
        return plain_error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let permit = match tokio::time::timeout(
        Duration::from_secs(8),
        state.playback_slots.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return plain_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Playback is busy; retry shortly",
            )
        }
    };
    // Host only, never the signed upstream URL, appears in warnings.
    let host = Url::parse(&claims.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned));
    match proxy_resource(&state, claims, &rest, method, &headers, permit).await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(target: "play_engine::proxy", host = host.as_deref().unwrap_or("unknown"), reason = %err, "upstream media request failed");
            plain_error(StatusCode::BAD_GATEWAY, "Upstream playback request failed")
        }
    }
}

async fn proxy_resource(
    state: &AppState,
    claims: Claims,
    rest: &str,
    method: Method,
    client_headers: &HeaderMap,
    permit: OwnedSemaphorePermit,
) -> Result<Response> {
    let expects_playlist = rest.to_ascii_lowercase().ends_with(".m3u8");
    // VidZee ranges address the PNG wrapper, not the TS payload we emit. Fetch
    // the (small) wrapped segment whole, unwrap, then answer with full bytes.
    let range = if method == Method::GET && claims.agent != Agent::VidZee {
        bytes_header(client_headers, RANGE.as_str())
    } else {
        None
    };
    let upstream_method = if expects_playlist || claims.agent == Agent::VidZee {
        Method::GET
    } else {
        method.clone()
    };
    let (final_url, upstream) = fetch_follow(
        state.resolver.http(),
        upstream_method,
        &claims.url,
        claims.agent,
        claims.referer.as_deref(),
        range.as_deref(),
        Duration::from_secs(10),
    )
    .await?;
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let relay_status = if status.is_client_error() {
            status
        } else {
            StatusCode::BAD_GATEWAY
        };
        return Ok(plain_error(
            relay_status,
            "Playback is unavailable at the upstream source",
        ));
    }
    let upstream_type = bytes_header(upstream.headers(), CONTENT_TYPE.as_str());
    let is_playlist = expects_playlist
        || upstream_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("mpegurl"));

    if is_playlist {
        let length_ok = upstream
            .content_length()
            .is_none_or(|len| len <= MAX_PLAYLIST_BYTES as u64);
        if !length_ok {
            bail!("playlist is too large");
        }
        let raw = read_limited(upstream, MAX_PLAYLIST_BYTES, Duration::from_secs(8)).await?;
        let text = String::from_utf8(raw).context("playlist was not UTF-8")?;
        let public_base = state.public_base(client_headers);
        let rewritten = hls::rewrite_playlist(&text, &final_url, |url, hint| {
            let child = state.codec.issue(
                url.as_str(),
                claims.agent,
                claims.referer.as_deref(),
                now_secs(),
            )?;
            Ok(format!(
                "{public_base}/p/{child}/{}",
                resource_suffix(url, hint, claims.agent)
            ))
        })?;
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(rewritten)
        };
        let response = add_cors(Response::builder().status(StatusCode::OK))
            .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(CACHE_CONTROL, "no-store")
            .body(body)?;
        return Ok(response);
    }

    if claims.agent == Agent::VidZee {
        let wrapped =
            read_limited(upstream, MAX_WRAPPED_SEGMENT_BYTES, Duration::from_secs(25)).await?;
        let payload = unwrap_png_ts(&wrapped).unwrap_or(wrapped);
        let length = payload.len();
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(payload)
        };
        return Ok(add_cors(Response::builder().status(StatusCode::OK))
            .header(CONTENT_TYPE, "video/mp2t")
            .header(CONTENT_LENGTH, length.to_string())
            .header(CACHE_CONTROL, "private, max-age=60")
            .body(body)?);
    }

    let content_type = media_content_type(rest, upstream_type.as_deref());
    let mut builder = add_cors(Response::builder().status(status))
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, "private, max-age=60");
    for name in [
        CONTENT_LENGTH,
        CONTENT_RANGE,
        ACCEPT_RANGES,
        ETAG,
        LAST_MODIFIED,
    ] {
        if let Some(value) = upstream
            .headers()
            .get(name.as_str())
            .and_then(|v| v.to_str().ok())
        {
            if let Ok(value) = HeaderValue::from_str(value) {
                builder = builder.header(name, value);
            }
        }
    }
    if method == Method::HEAD {
        return Ok(builder.body(Body::empty())?);
    }
    let byte_stream = upstream.bytes_stream();
    let guarded = stream! {
        let _permit = permit;
        let mut byte_stream = Box::pin(byte_stream);
        while let Some(item) = byte_stream.next().await {
            match item {
                Ok(chunk) => yield Ok::<_, std::io::Error>(chunk),
                Err(_) => {
                    yield Err(std::io::Error::other("upstream media stream interrupted"));
                    break;
                }
            }
        }
    };
    Ok(builder.body(Body::from_stream(guarded))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Agent;

    #[test]
    fn capabilities_round_trip_and_reject_tampering_and_expiry() {
        let codec = TokenCodec::new(b"a sufficiently long test-only signing key", 3600);
        let token = codec
            .issue(
                "https://cdn.example/master.m3u8?token=a",
                Agent::Movy,
                Some("https://www.movy.sx/"),
                1_000,
            )
            .unwrap();
        let claims = codec.verify(&token, 1_100).unwrap();
        assert_eq!(claims.url, "https://cdn.example/master.m3u8?token=a");
        assert_eq!(claims.agent, Agent::Movy);
        assert_eq!(claims.expires, 4_600);
        let mut tampered = token.into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        assert!(codec
            .verify(std::str::from_utf8(&tampered).unwrap(), 1_100)
            .is_err());
        let valid = codec
            .issue("https://cdn.example/a", Agent::Chrome, None, 1_000)
            .unwrap();
        assert!(codec.verify(&valid, 4_600).is_err());
        assert!(codec.verify(&valid, 4_599).is_ok());
        assert!(codec.verify("nonsense", 1_100).is_err());
    }

    #[test]
    fn capabilities_reject_private_or_non_http_targets() {
        let codec = TokenCodec::new(b"a sufficiently long test-only signing key", 3600);
        for bad in [
            "http://127.0.0.1/a",
            "file:///etc/passwd",
            "http://169.254.169.254/latest",
        ] {
            // Some targets are rejected before a capability can even be minted.
            if let Ok(token) = codec.issue(bad, Agent::Chrome, None, 1_000) {
                assert!(
                    codec.verify(&token, 1_001).is_err(),
                    "{bad} should be rejected"
                );
            }
        }
    }

    #[test]
    fn ssrf_ranges_are_blocked_but_public_ips_are_allowed() {
        for raw in [
            "127.0.0.1",
            "10.0.0.2",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "192.0.2.5",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
        ] {
            assert!(
                !is_public_ip(raw.parse().unwrap()),
                "{raw} should be private/reserved"
            );
        }
        for raw in [
            "1.1.1.1",
            "8.8.8.8",
            "142.250.72.14",
            "2606:4700:4700::1111",
        ] {
            assert!(is_public_ip(raw.parse().unwrap()), "{raw} should be public");
        }
    }

    #[test]
    fn suffix_choices_preserve_codecs_and_disguised_ts() {
        let hls = "https://cdn.example/v/index.m3u8?x=1".parse().unwrap();
        assert_eq!(
            resource_suffix(&hls, ResourceHint::Playlist, Agent::Chrome),
            "stream.m3u8"
        );
        let segments = [
            ("https://cdn.example/page-0.html?t=x", "segment.ts"),
            ("https://cdn.example/a.m4s", "segment.m4s"),
            ("https://cdn.example/init.mp4", "segment.mp4"),
            ("https://cdn.example/sub.vtt", "segment.vtt"),
            ("https://cdn.example/key", "segment.ts"),
        ];
        for (raw, expected) in segments {
            let url: Url = raw.parse().unwrap();
            assert_eq!(
                resource_suffix(&url, ResourceHint::Media, Agent::Chrome),
                expected
            );
        }
        assert_eq!(
            resource_suffix(&hls, ResourceHint::Key, Agent::Chrome),
            "key.bin"
        );
        let fmp4_disguised = "https://cdn.example/playlist_000.jpg"
            .parse::<Url>()
            .unwrap();
        assert_eq!(
            resource_suffix(&fmp4_disguised, ResourceHint::Media, Agent::Cinejoy),
            "segment.m4s"
        );
        assert_eq!(
            resource_suffix(&fmp4_disguised, ResourceHint::Media, Agent::Chrome),
            "segment.ts"
        );
    }

    #[test]
    fn unwraps_ts_from_custom_png_chunk_and_sync_scan() {
        use crate::types::Agent;
        assert!(direct_request_headers(Agent::Movy, None)
            .iter()
            .any(|(k, v)| k == "Referer" && v == "https://www.movy.sx/"));

        let mut ts = vec![0u8; 188 * 3];
        for chunk in ts.chunks_mut(188) {
            chunk[0] = 0x47;
            chunk[1] = 0x11;
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&(ts.len() as u32).to_be_bytes());
        png.extend_from_slice(b"tsDa");
        png.extend_from_slice(&ts);
        png.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
        png.extend_from_slice(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0, 0, 0, 0]);
        assert_eq!(unwrap_png_ts(&png).unwrap(), ts);

        // A different chunk type with TS sync bytes embedded also works.
        let mut fallback = b"\x89PNG\r\n\x1a\n".to_vec();
        fallback.extend_from_slice(&(ts.len() as u32).to_be_bytes());
        fallback.extend_from_slice(b"IDAT");
        fallback.extend_from_slice(&ts);
        fallback.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(unwrap_png_ts(&fallback).unwrap(), ts);
        assert!(unwrap_png_ts(b"not a png").is_none());
        let mut noise = b"\x89PNG\r\n\x1a\n".to_vec();
        noise.extend_from_slice(&[0u8; 500]);
        assert!(unwrap_png_ts(&noise).is_none());
    }

    #[tokio::test]
    async fn loopback_destinations_fail_validation() {
        let url = Url::parse("http://localhost:8080/secret").unwrap();
        assert!(validate_public_url(&url).await.is_err());
        let ipv6 = Url::parse("http://[::1]/secret").unwrap();
        assert!(validate_public_url(&ipv6).await.is_err());
    }
}
