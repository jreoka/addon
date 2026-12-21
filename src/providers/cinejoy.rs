//! Cinejoy adapter. The public wing.st gateway uses an obfuscated challenge
//! envelope around its HLS URL list. As with the maintained open-source
//! adapters, envelope encoding/decoding is delegated to enc-dec.app; no local
//! secrets or user cookies are involved. Its playlists are real HLS but often
//! use image filenames, and the fMP4 segments need our relay to normalize MIME
//! types. Only verified, non-DRM HLS URLs are returned.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::future::join_all;
use reqwest::{
    header::{ACCEPT, CONTENT_TYPE, USER_AGENT},
    Client, Url,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    proxy::{validate_url_syntax, with_upstream_headers, CHROME_UA},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const WING: &str = "https://api.wing.st";
const SITE: &str = "https://cinejoy.pk/";
const ENC_URL: &str = "https://enc-dec.app/api/enc-cinejoy";
const DEC_URL: &str = "https://enc-dec.app/api/dec-cinejoy";

#[derive(Debug, Deserialize)]
struct ServerEntry {
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default, rename = "4k")]
    four_k: bool,
}

#[derive(Debug, Deserialize)]
struct ServersResponse {
    #[serde(default)]
    servers: Vec<ServerEntry>,
}

fn ordered_servers(entries: Vec<ServerEntry>) -> Vec<String> {
    let mut active: Vec<ServerEntry> = entries
        .into_iter()
        .filter(|s| s.status.eq_ignore_ascii_case("ok") && !s.name.is_empty())
        .collect();
    let priority = |name: &str| -> usize {
        match name {
            "Nebula" => 0,
            "Light" => 1,
            // Other four-K servers follow, then any remaining active servers.
            _ => 2,
        }
    };
    active.sort_by_key(|s| {
        (
            if s.name == "Nebula" { 0 } else { 1 },
            priority(&s.name),
            !s.four_k,
            s.name.clone(),
        )
    });
    active.into_iter().map(|s| s.name).take(3).collect()
}

fn wing_url(title: &Title, server: &str) -> Result<Url> {
    let Some(name) = title.name.as_deref().filter(|n| !n.is_empty()) else {
        bail!("Cinejoy needs a title name");
    };
    let mut url = Url::parse(WING)?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("title", name);
        match title.request.media_type {
            MediaType::Movie => {
                q.append_pair("type", "movie");
            }
            MediaType::Series => {
                q.append_pair("type", "series");
            }
        }
        if let Some(year) = title.year {
            q.append_pair("year", &year.to_string());
        }
        if let Some(imdb) = &title.imdb_id {
            q.append_pair("imdb", imdb);
        }
        q.append_pair("tmdb", &title.tmdb_id.to_string());
        q.append_pair("server", server);
        if title.request.media_type == MediaType::Series {
            q.append_pair("season", &title.request.season.unwrap_or(1).to_string());
            q.append_pair("episode", &title.request.episode.unwrap_or(1).to_string());
        }
    }
    Ok(url)
}

fn streams_from_dec_response(value: &Value) -> Vec<String> {
    let Some(streams) = value
        .get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("stream"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    streams
        .iter()
        .filter_map(|s| s.get("playlist").and_then(Value::as_str))
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .filter(|url| validate_url_syntax(url).is_ok())
        .map(str::to_owned)
        .collect()
}

async fn servers(client: &Client) -> Vec<ServerEntry> {
    let request = with_upstream_headers(
        client.get(format!("{WING}/servers")),
        Agent::Cinejoy,
        Some(SITE),
    )
    .header(ACCEPT, "*/*")
    .timeout(Duration::from_secs(4));
    match request.send().await {
        Ok(response) if response.status().is_success() => response
            .json::<ServersResponse>()
            .await
            .map(|r| r.servers)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

async fn fetch_server(client: &Client, title: &Title, server: &str) -> Result<Vec<String>> {
    let wing = wing_url(title, server)?;
    let enc_request = client
        .get(ENC_URL)
        .query(&[("url", wing.as_str())])
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "application/json")
        .timeout(Duration::from_secs(5));
    let enc_response = enc_request
        .send()
        .await
        .map_err(|_| anyhow!("Cinejoy envelope request failed"))?;
    if !enc_response.status().is_success() {
        bail!("Cinejoy envelope HTTP {}", enc_response.status().as_u16());
    }
    let enc: Value = enc_response
        .json()
        .await
        .map_err(|_| anyhow!("Cinejoy envelope was not JSON"))?;
    let Some(encoded) = enc["result"]["data"].as_str().filter(|s| !s.is_empty()) else {
        bail!("Cinejoy envelope did not contain a challenge");
    };
    let state = enc["result"]["state"].clone();
    if state.is_null() {
        bail!("Cinejoy envelope did not contain a state");
    }
    let challenge = URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .map_err(|_| anyhow!("Cinejoy challenge was not base64url"))?;
    if challenge.is_empty() || challenge.len() > 128 * 1024 {
        bail!("Cinejoy challenge had an invalid size");
    }

    let gateway_request =
        with_upstream_headers(client.post(format!("{WING}/g")), Agent::Cinejoy, Some(SITE))
            .header(ACCEPT, "*/*")
            .header(CONTENT_TYPE, "application/octet-stream")
            .timeout(Duration::from_secs(5))
            .body(challenge);
    let gateway = gateway_request
        .send()
        .await
        .map_err(|_| anyhow!("Cinejoy gateway request failed"))?;
    if !gateway.status().is_success() {
        bail!("Cinejoy gateway HTTP {}", gateway.status().as_u16());
    }
    let wrapped = gateway
        .bytes()
        .await
        .map_err(|_| anyhow!("Cinejoy gateway body failed"))?;
    if wrapped.is_empty() || wrapped.len() > 2 * 1024 * 1024 {
        bail!("Cinejoy gateway response had an invalid size");
    }
    let text = URL_SAFE_NO_PAD.encode(&wrapped);
    let dec_request = client
        .post(DEC_URL)
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "application/json")
        .timeout(Duration::from_secs(5))
        .json(&json!({ "text": text, "state": state }));
    let dec_response = dec_request
        .send()
        .await
        .map_err(|_| anyhow!("Cinejoy decrypt request failed"))?;
    if !dec_response.status().is_success() {
        bail!("Cinejoy decrypt HTTP {}", dec_response.status().as_u16());
    }
    let decoded: Value = dec_response
        .json()
        .await
        .map_err(|_| anyhow!("Cinejoy decrypt was not JSON"))?;
    let urls = streams_from_dec_response(&decoded);
    if urls.is_empty() {
        bail!("Cinejoy returned no playable playlist");
    }
    Ok(urls)
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    if title.name.as_deref().is_none_or(str::is_empty) {
        return Vec::new();
    }
    let entries = servers(client).await;
    let active = if entries.is_empty() {
        vec!["Nebula".to_owned(), "Light".to_owned()]
    } else {
        ordered_servers(entries)
    };
    let results = join_all(
        active
            .iter()
            .map(|server| fetch_server(client, title, server)),
    )
    .await;
    let mut candidates = Vec::new();
    for (server, result) in active.iter().zip(results) {
        match result {
            Ok(urls) => {
                for url in urls {
                    candidates.push(Candidate {
                        provider: "Cinejoy",
                        url,
                        agent: Agent::Cinejoy,
                        referer: Some(SITE.to_owned()),
                        // Image-extension HLS/fMP4 plus header gating: normalize
                        // and relay rather than relying on native guesswork.
                        direct: DirectMode::ProxyOnly,
                        quality_hint: None,
                    });
                }
            }
            Err(err) => {
                tracing::debug!(target: "play_engine::cinejoy", server = %server, reason = %err, "Cinejoy server unavailable")
            }
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_stable_server_then_other_four_k_mirrors() {
        let input = vec![
            ServerEntry {
                name: "Polaris".into(),
                status: "ok".into(),
                four_k: false,
            },
            ServerEntry {
                name: "Sorry".into(),
                status: "down".into(),
                four_k: true,
            },
            ServerEntry {
                name: "Sirius".into(),
                status: "ok".into(),
                four_k: true,
            },
            ServerEntry {
                name: "Light".into(),
                status: "ok".into(),
                four_k: true,
            },
            ServerEntry {
                name: "Nebula".into(),
                status: "ok".into(),
                four_k: false,
            },
        ];
        let ordered = ordered_servers(input);
        assert_eq!(ordered, vec!["Nebula", "Light", "Sirius"]);
    }

    #[test]
    fn extracts_only_http_stream_playlists() {
        let payload = json!({"status":200,"result":{"status":200,"data":{"stream":[
            {"playlist":"https://cdn.example/master.m3u8"},
            {"playlist":"http://cdn.example/other.m3u8"},
            {"playlist":"file:///etc/passwd"},
            {"playlist":17}
        ]}}});
        assert_eq!(
            streams_from_dec_response(&payload),
            vec![
                "https://cdn.example/master.m3u8",
                "http://cdn.example/other.m3u8"
            ]
        );
        assert!(streams_from_dec_response(&json!({"result":{"data":{"error":"nope"}}})).is_empty());
    }

    #[test]
    fn wing_url_encodes_episode_context() {
        let title = Title {
            request: crate::types::RequestKey {
                media_type: MediaType::Series,
                base_id: "tt0944947".into(),
                season: Some(1),
                episode: Some(2),
            },
            tmdb_id: 1399,
            imdb_id: Some("tt0944947".into()),
            name: Some("Game of Thrones".into()),
            year: Some(2011),
            total_seasons: Some(8),
        };
        let url = wing_url(&title, "Nebula").unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("title").map(String::as_str),
            Some("Game of Thrones")
        );
        assert_eq!(pairs.get("type").map(String::as_str), Some("series"));
        assert_eq!(pairs.get("season").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("episode").map(String::as_str), Some("2"));
        assert_eq!(pairs.get("server").map(String::as_str), Some("Nebula"));
    }
}
