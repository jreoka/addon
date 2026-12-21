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

const ORIGIN_URL: &str = "https://player.autoembed.cc";

fn parse_candidates(value: &Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut push_url = |raw: &str| {
        if out.len() >= 3 {
            return;
        }
        if validate_url_syntax(raw).is_ok() && raw.contains(".m3u8") && !out.iter().any(|c: &Candidate| c.url == raw) {
            out.push(Candidate {
                provider: "AutoEmbed",
                url: raw.to_owned(),
                agent: Agent::AutoEmbed,
                referer: Some(format!("{ORIGIN_URL}/")),
                direct: DirectMode::ProxyOnly,
                quality_hint: None,
            });
        }
    };
    if let Some(url) = value.get("source").or_else(|| value.get("url")).and_then(Value::as_str) {
        push_url(url);
    }
    if let Some(items) = value.get("sources").and_then(Value::as_array) {
        for item in items {
            if let Some(url) = item.get("file").or_else(|| item.get("url")).and_then(Value::as_str) {
                push_url(url);
            }
        }
    }
    if let Some(video) = value.get("videoSource").and_then(Value::as_str) {
        push_url(video);
    }
    out
}

async fn query_server(client: &Client, url: Url, referer: &str) -> Result<Vec<Candidate>> {
    validate_public_url(&url).await?;
    let res = with_upstream_headers(client.get(url), Agent::AutoEmbed, Some(referer))
        .header(ACCEPT, "application/json,text/plain,*/*")
        .header(ORIGIN, ORIGIN_URL)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("AutoEmbed request failed")?;
    if !res.status().is_success() {
        bail!("AutoEmbed HTTP {}", res.status().as_u16());
    }
    let bytes = read_limited(res, 256 * 1024, Duration::from_secs(5)).await?;
    let json: Value = serde_json::from_slice(&bytes).context("AutoEmbed response was not JSON")?;
    Ok(parse_candidates(&json))
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Vec<Candidate>> {
    let id = title.tmdb_id;
    let referer = match title.request.media_type {
        MediaType::Movie => format!("{ORIGIN_URL}/embed/movie/{id}"),
        MediaType::Series => format!(
            "{ORIGIN_URL}/embed/tv/{id}/{}/{}",
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1)
        ),
    };
    let servers = [1u8, 2u8, 3u8];
    let mut out = Vec::new();
    for server in servers {
        let raw = match title.request.media_type {
            MediaType::Movie => format!("https://autoembed.co/api/movie?id={id}&server={server}"),
            MediaType::Series => format!(
                "https://autoembed.co/api/tv?id={id}&s={}&e={}&server={server}",
                title.request.season.unwrap_or(1),
                title.request.episode.unwrap_or(1)
            ),
        };
        let Ok(url) = Url::parse(&raw) else { continue };
        if let Ok(found) = query_server(client, url, &referer).await {
            for item in found {
                if !out.iter().any(|c: &Candidate| c.url == item.url) {
                    out.push(item);
                }
            }
            if !out.is_empty() {
                break;
            }
        }
    }
    Ok(out)
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!(target: "play_engine::autoembed", reason = %err, "AutoEmbed unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_autoembed_sources() {
        let json: Value = serde_json::from_str(
            r#"{"videoSource":"https://cdn.example/stream.m3u8","sources":[{"url":"https://cdn2.example/master.m3u8"}]}"#
        ).unwrap();
        let list = parse_candidates(&json);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].provider, "AutoEmbed");
    }
}
