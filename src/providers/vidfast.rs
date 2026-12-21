use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::{
    header::{ACCEPT, ORIGIN},
    Client, Url,
};
use serde_json::Value;

use crate::{
    proxy::{read_limited, validate_public_url, validate_url_syntax, with_upstream_headers},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const ORIGIN_URL: &str = "https://vidfast.pro";

fn extract_stream_url(value: &Value) -> Option<String> {
    if let Some(url) = value.get("url").and_then(Value::as_str) {
        if validate_url_syntax(url).is_ok() && (url.contains(".m3u8") || url.contains("playlist")) {
            return Some(url.to_owned());
        }
    }
    if let Some(list) = value.get("sources").and_then(Value::as_array) {
        for item in list {
            if let Some(url) = item.get("file").or_else(|| item.get("url")).and_then(Value::as_str) {
                if validate_url_syntax(url).is_ok() && (url.contains(".m3u8") || url.contains("playlist")) {
                    return Some(url.to_owned());
                }
            }
        }
    }
    if let Some(stream) = value.get("stream").and_then(Value::as_str) {
        if validate_url_syntax(stream).is_ok() && (stream.contains(".m3u8") || stream.contains("playlist")) {
            return Some(stream.to_owned());
        }
    }
    None
}

async fn fetch_json(client: &Client, url: Url, referer: &str) -> Result<Value> {
    validate_public_url(&url).await?;
    let res = with_upstream_headers(client.get(url), Agent::VidFast, Some(referer))
        .header(ACCEPT, "application/json,text/plain,*/*")
        .header(ORIGIN, ORIGIN_URL)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("VidFast request failed")?;
    if !res.status().is_success() {
        bail!("VidFast HTTP {}", res.status().as_u16());
    }
    let bytes = read_limited(res, 256 * 1024, Duration::from_secs(5)).await?;
    serde_json::from_slice(&bytes).context("VidFast response was not JSON")
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Vec<Candidate>> {
    let path = match title.request.media_type {
        MediaType::Movie => format!("movie/{}", title.tmdb_id),
        MediaType::Series => format!(
            "tv/{}/{}/{}",
            title.tmdb_id,
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1)
        ),
    };
    let referer = format!("{ORIGIN_URL}/{path}");
    let endpoints = [
        format!("{ORIGIN_URL}/api/source/{path}"),
        format!("{ORIGIN_URL}/api/streams/{path}"),
    ];
    let mut found = Vec::new();
    for raw in endpoints {
        let Ok(url) = Url::parse(&raw) else { continue };
        let Ok(json) = fetch_json(client, url, &referer).await else { continue };
        if let Some(stream_url) = extract_stream_url(&json) {
            found.push(Candidate {
                provider: "VidFast",
                url: stream_url,
                agent: Agent::VidFast,
                referer: Some(format!("{ORIGIN_URL}/")),
                direct: DirectMode::ProxyOnly,
                quality_hint: None,
            });
            break;
        }
    }
    Ok(found)
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!(target: "play_engine::vidfast", reason = %err, "VidFast unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_m3u8_from_multiple_shapes() {
        let a: Value = serde_json::from_str(r#"{"url":"https://cdn.example/master.m3u8"}"#).unwrap();
        assert_eq!(extract_stream_url(&a).as_deref(), Some("https://cdn.example/master.m3u8"));
        let b: Value = serde_json::from_str(r#"{"sources":[{"file":"https://cdn.example/playlist/index.m3u8"}]}"#).unwrap();
        assert_eq!(extract_stream_url(&b).as_deref(), Some("https://cdn.example/playlist/index.m3u8"));
        let c: Value = serde_json::from_str(r#"{"url":"file:///etc/passwd"}"#).unwrap();
        assert!(extract_stream_url(&c).is_none());
    }
}
