//! VidSrc adapter.
//!
//! Walks the same public player bootstrap a browser uses: lookup → embed
//! config → player config → signed source list → per-host playback token.
//! The source list also supplies an iOS-compatible native HLS route whose
//! playlists already have tokens on every child URL. We use that route so the
//! proxy only has to rewrite URIs and relay bytes; it does not touch DRM.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Client, Method, Url};
use serde_json::Value;

use crate::{
    proxy::{fetch_follow, read_limited, validate_public_url, validate_url_syntax},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const API_ORIGIN: &str = "https://vidsrc.sh";

fn json_after_marker<'a>(html: &'a str, marker: &str) -> Result<&'a str> {
    let start = html
        .find(marker)
        .ok_or_else(|| anyhow!("player config marker missing"))?
        + marker.len();
    let rest = &html[start..];
    let end = rest
        .find(";</script>")
        .or_else(|| rest.find(";\n"))
        .or_else(|| rest.find("; "))
        .ok_or_else(|| anyhow!("player config terminator missing"))?;
    Ok(&rest[..end])
}

async fn get_bounded(
    client: &Client,
    url: &str,
    referer: &str,
    limit: usize,
) -> Result<(Url, Vec<u8>)> {
    let (final_url, response) = fetch_follow(
        client,
        Method::GET,
        url,
        Agent::Chrome,
        Some(referer),
        None,
        Duration::from_secs(6),
    )
    .await?;
    if !response.status().is_success() {
        bail!("VidSrc upstream HTTP {}", response.status().as_u16());
    }
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        bail!("VidSrc response exceeded size limit");
    }
    let body = read_limited(response, limit, Duration::from_secs(6)).await?;
    Ok((final_url, body))
}

fn parse_source_id(data: &Value) -> Option<(Url, String)> {
    // Normal native-HLS route looks like https://stream-host/plac/<ID>/master.m3u8.
    if let Some(urls) = data.get("cast_urls").and_then(Value::as_array) {
        for raw in urls.iter().filter_map(Value::as_str) {
            let Ok(url) = Url::parse(raw) else { continue };
            if url.scheme() != "https" {
                continue;
            }
            let segments: Vec<String> = url
                .path_segments()?
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if let Some(pos) = segments.iter().position(|s| s == "plac") {
                if let Some(id) = segments.get(pos + 1).filter(|id| {
                    id.len() >= 20
                        && id.len() <= 200
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                }) {
                    return Some((url, id.clone()));
                }
            }
        }
    }
    // Backward-compatible plaintext stream_urls array.
    if let Some(urls) = data.get("stream_urls").and_then(Value::as_array) {
        for raw in urls.iter().filter_map(Value::as_str) {
            let Ok(url) = Url::parse(raw) else { continue };
            if url.scheme() != "https" {
                continue;
            }
            let segments: Vec<String> = url
                .path_segments()?
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if let Some((_, id)) = segments
                .iter()
                .find(|s| s.starts_with("pli") || s.starts_with("plp"))
                .zip(segments.get(1))
            {
                if id.len() >= 20
                    && id.len() <= 200
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Some((url, id.clone()));
                }
            }
        }
    }
    None
}

fn parse_token_response(raw: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(raw)?.trim();
    let token = if text.starts_with('{') || text.starts_with('[') {
        let value: Value = serde_json::from_str(text)?;
        match value {
            Value::String(s) => s,
            Value::Object(map) => ["token", "data", "string", "result"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .unwrap_or("")
                .to_owned(),
            _ => String::new(),
        }
    } else {
        text.trim_matches('"').to_owned()
    };
    if token.len() < 20
        || token.len() > 4096
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("VidSrc playback token was invalid");
    }
    Ok(token)
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Option<Candidate>> {
    let mut lookup = Url::parse(&format!("{API_ORIGIN}/vs_src.php"))?;
    {
        let mut q = lookup.query_pairs_mut();
        q.append_pair("type", title.request.media_type.provider_path())
            .append_pair("id", &title.tmdb_id.to_string());
        if title.request.media_type == MediaType::Series {
            q.append_pair("season", &title.request.season.unwrap_or(1).to_string())
                .append_pair("episode", &title.request.episode.unwrap_or(1).to_string());
        }
    }
    let (_, raw) = get_bounded(
        client,
        lookup.as_str(),
        &format!("{API_ORIGIN}/"),
        128 * 1024,
    )
    .await?;
    let lookup_json: Value = serde_json::from_slice(&raw).context("VidSrc lookup was not JSON")?;
    let Some(src) = lookup_json.get("src").and_then(Value::as_str) else {
        return Ok(None);
    };
    let embed_url = validate_url_syntax(src)?;
    if embed_url.scheme() != "https" {
        bail!("VidSrc embed was not HTTPS");
    }
    let api_referer = format!("{API_ORIGIN}/");
    let (embed_url, raw) =
        get_bounded(client, embed_url.as_str(), &api_referer, 1024 * 1024).await?;
    let embed_html = String::from_utf8(raw).context("VidSrc embed was not UTF-8")?;
    let cfg_raw = json_after_marker(&embed_html, "window.CFG = ")?;
    let cfg: Value = serde_json::from_str(cfg_raw).context("VidSrc embed config was invalid")?;
    let Some(player_path) = cfg.get("playerUrl").and_then(Value::as_str) else {
        return Ok(None);
    };
    let player_url = embed_url
        .join(player_path)
        .context("VidSrc player URL was invalid")?;
    if player_url.scheme() != "https" || player_url.host_str() != embed_url.host_str() {
        bail!("VidSrc player left its embed host");
    }
    let embed_origin = format!("{}/", player_url.origin().ascii_serialization());
    validate_public_url(&player_url).await?;
    let (_, raw) = get_bounded(client, player_url.as_str(), &embed_origin, 2 * 1024 * 1024).await?;
    let player_html = String::from_utf8(raw).context("VidSrc player was not UTF-8")?;
    let config_raw = json_after_marker(&player_html, "window.CONFIG = ")?;
    let config: Value =
        serde_json::from_str(config_raw).context("VidSrc player config was invalid")?;
    if config.get("rateLimited").and_then(Value::as_bool) == Some(true) {
        bail!("VidSrc is rate limiting this server");
    }
    let Some(api_token) = config.get("apiToken").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(api_base) = config.get("api").and_then(Value::as_str) else {
        return Ok(None);
    };
    let mut streams_url = Url::parse(api_base).context("VidSrc stream API URL was invalid")?;
    if streams_url.scheme() != "https" {
        bail!("VidSrc stream API was not HTTPS");
    }
    streams_url
        .query_pairs_mut()
        .append_pair("api_token", api_token);
    let (_, raw) =
        get_bounded(client, streams_url.as_str(), &embed_origin, 2 * 1024 * 1024).await?;
    let streams: Value = serde_json::from_slice(&raw).context("VidSrc stream API was not JSON")?;
    let status_ok = match streams.get("status_code") {
        Some(Value::String(code)) => code == "200",
        Some(Value::Number(code)) => code.as_u64() == Some(200),
        _ => false,
    };
    if !status_ok {
        bail!("VidSrc stream API did not return a stream");
    }
    let Some(data) = streams.get("data") else {
        return Ok(None);
    };
    let Some((cast_url, stream_id)) = parse_source_id(data) else {
        return Ok(None);
    };
    let Some(generation_token) = streams
        .get("gen_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(Some(api_token))
    else {
        return Ok(None);
    };

    let mut token_url = cast_url.join("/generate.php")?;
    token_url
        .query_pairs_mut()
        .append_pair("api_token", generation_token);
    let (_, raw) = get_bounded(client, token_url.as_str(), &embed_origin, 16 * 1024).await?;
    let playback_token = parse_token_response(&raw)?;

    // Native HLS route: the master and all of its children carry their tokens.
    let mut master = cast_url;
    master.set_path(&format!("/pli/{stream_id}"));
    master.set_query(None);
    master
        .query_pairs_mut()
        .append_pair("token", &playback_token);
    // Keep header profiles free of values that cannot be represented in HTTP.
    if embed_origin.bytes().any(|b| b.is_ascii_control()) {
        bail!("VidSrc embed origin was invalid");
    }
    Ok(Some(Candidate {
        provider: "VidSrc",
        url: master.into(),
        agent: Agent::Chrome,
        referer: Some(embed_origin),
        // Playback JWTs are minted for this server's IP range and the media
        // origin checks the embed Referer. Keep it behind the relay.
        direct: DirectMode::ProxyOnly,
        quality_hint: None,
    }))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(Some(candidate)) => vec![candidate],
        Ok(None) => Vec::new(),
        Err(err) => {
            tracing::debug!(target: "play_engine::vidsrc", reason = %err, "VidSrc unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_from_inline_script() {
        let html = r#"<html><script>window.CFG = {"playerUrl":"/embed/player/movie/578?vs=abc","autoStart":false};</script></html>"#;
        let raw = json_after_marker(html, "window.CFG = ").unwrap();
        let v: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(v["playerUrl"], "/embed/player/movie/578?vs=abc");
        assert!(json_after_marker("<html></html>", "window.CFG = ").is_err());
    }

    #[test]
    fn extracts_stream_id_from_cast_url_only_when_safe() {
        let data = serde_json::json!({
            "cast_urls": ["https://artisanbreadjournal.space/plac/B8bpP3FNY7_yXeuKCZWbmzgovG6lY8JGnab_KTd8zcsaz6iAoKaBKHjl7Var1t8r0vFFwTbppXFd8Y1pKN65-WqEQfgHbw/master.m3u8"]
        });
        let (url, id) = parse_source_id(&data).unwrap();
        assert_eq!(url.host_str(), Some("artisanbreadjournal.space"));
        assert!(id.starts_with("B8bpP3FNY7_"));
        let hostile = serde_json::json!({"cast_urls": ["http://127.0.0.1/plac/AAAAAAAAAAAAAAAAAAAAAAAA/master.m3u8"]});
        assert!(parse_source_id(&hostile).is_none());
    }

    #[test]
    fn parses_plain_and_json_playback_tokens() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJteS1hdXRoIn0.signature_1234567890";
        assert_eq!(parse_token_response(token.as_bytes()).unwrap(), token);
        let json = serde_json::json!({"token": token}).to_string();
        assert_eq!(parse_token_response(json.as_bytes()).unwrap(), token);
        assert!(parse_token_response(b"invalid or mismatched api token").is_err());
        assert!(parse_token_response(b"<html>error</html>").is_err());
    }
}
