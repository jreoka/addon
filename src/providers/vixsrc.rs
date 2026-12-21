//! VixSrc adapter.
//!
//! VixSrc resolves a TMDb id to an embed token, whose HTML bootstraps a master
//! HLS URL plus a short-lived playlist token. Only plain HTTP requests are
//! needed for the normal player flow; DRM/challenge pages produce no result.

use std::{sync::LazyLock, time::Duration};

use anyhow::{bail, Context, Result};
use regex::Regex;
use reqwest::{header::ACCEPT, Client, Url};

use crate::{
    proxy::{read_limited, validate_public_url, with_upstream_headers},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const ORIGIN: &str = "https://vixsrc.to";

static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"'token'\s*:\s*'([^']+)'"#).expect("valid token regex"));
static EXPIRES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"'expires'\s*:\s*'([^']+)'"#).expect("valid expires regex"));
static PLAYLIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"url\s*:\s*'([^']+)'"#).expect("valid playlist regex"));

async fn get_text(client: &Client, url: Url, referer: &str, limit: usize) -> Result<String> {
    validate_public_url(&url).await?;
    let request = with_upstream_headers(client.get(url), Agent::Chrome, Some(referer))
        .header(ACCEPT, "application/json, text/html;q=0.9, */*;q=0.8")
        .timeout(Duration::from_secs(5));
    let response = request.send().await.context("VixSrc request failed")?;
    if !response.status().is_success() {
        bail!("VixSrc HTTP {}", response.status().as_u16());
    }
    let bytes = read_limited(response, limit, Duration::from_secs(5)).await?;
    String::from_utf8(bytes).context("VixSrc response was not UTF-8")
}

fn master_url(html: &str) -> Option<String> {
    let token = TOKEN_RE.captures(html)?.get(1)?.as_str();
    let expires = EXPIRES_RE.captures(html)?.get(1)?.as_str();
    let raw = PLAYLIST_RE.captures(html)?.get(1)?.as_str();
    let mut base = Url::parse(raw).ok()?;
    if base.scheme() != "https" || base.host_str() != Some("vixsrc.to") {
        return None;
    }
    base.query_pairs_mut()
        .append_pair("token", token)
        .append_pair("expires", expires)
        .append_pair("asn", "");
    Some(base.to_string())
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Option<Candidate>> {
    let path = match title.request.media_type {
        MediaType::Movie => format!("movie/{}", title.tmdb_id),
        MediaType::Series => format!(
            "tv/{}/{}/{}",
            title.tmdb_id,
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1)
        ),
    };
    let api_url = format!("{ORIGIN}/api/{path}?lang=en");
    let body = get_text(
        client,
        Url::parse(&api_url)?,
        &format!("{ORIGIN}/"),
        128 * 1024,
    )
    .await?;
    let json: serde_json::Value = serde_json::from_str(&body).context("VixSrc API was not JSON")?;
    let Some(src) = json.get("src").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if src.len() > 2048 {
        bail!("VixSrc returned an unexpectedly long embed path");
    }
    let mut embed_url = Url::parse(&format!("{ORIGIN}/"))?;
    embed_url = embed_url
        .join(src)
        .context("VixSrc returned an invalid embed path")?;
    if embed_url.host_str() != Some("vixsrc.to") || embed_url.scheme() != "https" {
        bail!("VixSrc embed left its origin");
    }
    let referer = format!("{ORIGIN}/{path}");
    let html = get_text(client, embed_url, &referer, 2 * 1024 * 1024).await?;
    let Some(url) = master_url(&html) else {
        return Ok(None);
    };
    Ok(Some(Candidate {
        provider: "VixSrc",
        url,
        agent: Agent::Chrome,
        referer: Some(format!("{ORIGIN}/")),
        // The master, media playlists, AES key and segments all answer with
        // CORS * and work with no custom request headers.
        direct: DirectMode::Universal,
        quality_hint: None,
    }))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(Some(candidate)) => vec![candidate],
        Ok(None) => Vec::new(),
        Err(err) => {
            tracing::debug!(target: "play_engine::vixsrc", reason = %err, "VixSrc unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_master_url_and_appends_signed_params() {
        let html = r#"<script>window.masterPlaylist = { params: { 'token': 'abc_-123', 'expires': '1900000000', 'asn': '' }, url: 'https://vixsrc.to/playlist/265530' };</script>"#;
        let url = master_url(html).unwrap();
        assert_eq!(
            url,
            "https://vixsrc.to/playlist/265530?token=abc_-123&expires=1900000000&asn="
        );
    }

    #[test]
    fn refuses_foreign_playlist_hosts() {
        let html = r#"{ 'token': 'x', 'expires': '1', url: 'https://attacker.example/x' }"#;
        assert!(master_url(html).is_none());
        assert!(master_url("no playlist here").is_none());
    }
}
