//! VidZee adapter (`core.vidzee.wtf`). It returns an HLS master with up to
//! 1080p. Playback requires Origin/Referer headers and its MPEG-TS segments
//! are wrapped in PNG (`tsDa` chunks); the relay unwraps them to plain TS for
//! Play's player. See `proxy::unwrap_png_ts`.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{
    header::{ACCEPT, REFERER},
    Client, Url,
};
use serde_json::Value;

use crate::{
    proxy::{validate_url_syntax, with_upstream_headers},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const CORE: &str = "https://core.vidzee.wtf";
const REFERER_VALUE: &str = "https://player.vidzee.wtf/";

fn api_url(title: &Title) -> Result<Url> {
    let id = title.tmdb_id;
    let raw = match title.request.media_type {
        MediaType::Movie => format!("{CORE}/streams/movie/{id}?s=peak&e=0"),
        MediaType::Series => format!(
            "{CORE}/streams/tv/{id}/{}/{}?s=peak&e=0",
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1)
        ),
    };
    Ok(Url::parse(&raw)?)
}

fn parse_response(raw: &[u8]) -> Result<String> {
    let value: Value = serde_json::from_slice(raw).context("VidZee API was not JSON")?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        bail!("VidZee API error {error}");
    }
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .ok_or_else(|| anyhow!("VidZee response did not contain a stream URL"))?;
    validate_url_syntax(url)?;
    Ok(url.to_owned())
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Option<Candidate>> {
    let url = api_url(title)?;
    let request = with_upstream_headers(client.get(url), Agent::VidZee, Some(REFERER_VALUE))
        .header(ACCEPT, "application/json,text/plain,*/*")
        .header(REFERER, REFERER_VALUE)
        .timeout(Duration::from_secs(5));
    let response = request
        .send()
        .await
        .map_err(|_| anyhow!("VidZee request failed"))?;
    if !response.status().is_success() {
        bail!("VidZee HTTP {}", response.status().as_u16());
    }
    let raw = response
        .bytes()
        .await
        .map_err(|_| anyhow!("VidZee body failed"))?;
    if raw.len() > 256 * 1024 {
        bail!("VidZee response was unexpectedly large");
    }
    let playlist = parse_response(&raw)?;
    Ok(Some(Candidate {
        provider: "VidZee",
        url: playlist,
        agent: Agent::VidZee,
        referer: Some(REFERER_VALUE.to_owned()),
        // Raw requests need a player Origin/Referer and PNG-wrapped TS bytes
        // must be unwrapped for Play's bundled ffmpeg.
        direct: DirectMode::ProxyOnly,
        quality_hint: None,
    }))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(Some(candidate)) => vec![candidate],
        Ok(None) => Vec::new(),
        Err(err) => {
            tracing::debug!(target: "play_engine::vidzee", reason = %err, "VidZee unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_api_url_for_movie_and_episode() {
        let mut title = Title {
            request: crate::types::RequestKey {
                media_type: MediaType::Movie,
                base_id: "tt0073195".into(),
                season: None,
                episode: None,
            },
            tmdb_id: 578,
            imdb_id: None,
            name: None,
            year: None,
            total_seasons: None,
        };
        assert_eq!(
            api_url(&title).unwrap().as_str(),
            format!("{CORE}/streams/movie/578?s=peak&e=0")
        );
        title.request.media_type = MediaType::Series;
        title.request.season = Some(2);
        title.request.episode = Some(9);
        assert_eq!(
            api_url(&title).unwrap().as_str(),
            format!("{CORE}/streams/tv/578/2/9?s=peak&e=0")
        );
    }

    #[test]
    fn accepts_only_http_playlist_urls() {
        let good = br#"{"language":"Auto","url":"https://cdn.example/master.m3u8","headers":{}}"#;
        assert_eq!(
            parse_response(good).unwrap(),
            "https://cdn.example/master.m3u8"
        );
        assert!(parse_response(br#"{"error":"not found"}"#).is_err());
        assert!(parse_response(br#"{"url":"file:///etc/passwd"}"#).is_err());
        assert!(parse_response(br#"{"url":123}"#).is_err());
        assert!(parse_response(b"not json").is_err());
    }
}
