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

const ORIGIN_URL: &str = "https://rivestream.org";

fn extract_candidates(value: &Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let list = value
        .pointer("/data/sources")
        .or_else(|| value.get("sources"))
        .and_then(Value::as_array);
    if let Some(items) = list {
        for item in items {
            if out.len() >= 3 {
                break;
            }
            let Some(url) = item.get("url").or_else(|| item.get("file")).and_then(Value::as_str) else {
                continue;
            };
            if validate_url_syntax(url).is_ok()
                && (url.contains(".m3u8") || url.contains("playlist"))
                && !out.iter().any(|c: &Candidate| c.url == url)
            {
                out.push(Candidate {
                    provider: "RiveStream",
                    url: url.to_owned(),
                    agent: Agent::RiveStream,
                    referer: Some(format!("{ORIGIN_URL}/")),
                    direct: DirectMode::ProxyOnly,
                    quality_hint: None,
                });
            }
        }
    }
    out
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Vec<Candidate>> {
    let id = title.tmdb_id;
    let raw = match title.request.media_type {
        MediaType::Movie => format!("{ORIGIN_URL}/api/backendfetch?requestID=movieVideoProvider&id={id}&service=flowcast"),
        MediaType::Series => format!(
            "{ORIGIN_URL}/api/backendfetch?requestID=tvVideoProvider&id={id}&season={}&episode={}&service=flowcast",
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1)
        ),
    };
    let url = Url::parse(&raw)?;
    validate_public_url(&url).await?;
    let res = with_upstream_headers(client.get(url), Agent::RiveStream, Some(&format!("{ORIGIN_URL}/")))
        .header(ACCEPT, "application/json,text/plain,*/*")
        .header(ORIGIN, ORIGIN_URL)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("RiveStream request failed")?;
    if !res.status().is_success() {
        bail!("RiveStream HTTP {}", res.status().as_u16());
    }
    let bytes = read_limited(res, 256 * 1024, Duration::from_secs(5)).await?;
    let json: Value = serde_json::from_slice(&bytes).context("RiveStream response was not JSON")?;
    Ok(extract_candidates(&json))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!(target: "play_engine::rivestream", reason = %err, "RiveStream unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rivestream_data_sources() {
        let json: Value = serde_json::from_str(
            r#"{"data":{"sources":[{"url":"https://stream.example/master.m3u8"},{"url":"javascript:alert(1)"}]}}"#
        ).unwrap();
        let out = extract_candidates(&json);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].provider, "RiveStream");
    }
}
