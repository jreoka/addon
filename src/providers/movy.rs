//! Movy adapter (api.wecollege.net).
//!
//! Movy hands out obfuscated JSON source manifests. The `mvm1` transform below
//! is a small keyed XOR stream; it is implemented in pure safe Rust and needs
//! no browser or JavaScript runtime. The protocol was ported from the public
//! Direct Streams Providers implementation (see NOTICE.md).

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::{
    header::{ACCEPT, ACCEPT_LANGUAGE, ORIGIN, REFERER, USER_AGENT},
    Client, RequestBuilder,
};
use serde::Deserialize;

use crate::{
    proxy::CHROME_UA,
    types::{Agent, Candidate, DirectMode, Title},
};

const API: &str = "https://api.wecollege.net";
const SITE: &str = "https://www.movy.sx/";
const PRIMARY: [&str; 2] = ["miami", "boise"];
const FALLBACK: [&str; 4] = ["nashville", "reno", "seattle", "chicago"];

#[derive(Debug, Deserialize)]
struct SeedResponse {
    seed: String,
}

#[derive(Debug, Deserialize)]
struct MovyPayload {
    #[serde(default)]
    playlist: Option<String>,
    #[serde(default)]
    sources: Vec<MovySource>,
}

#[derive(Debug, Deserialize)]
struct MovySource {
    url: String,
    #[serde(default)]
    quality: String,
}

fn api_request(client: &Client, url: impl reqwest::IntoUrl) -> RequestBuilder {
    client
        .get(url)
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "*/*")
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header(ORIGIN, "https://www.movy.sx")
        .header(REFERER, SITE)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "cross-site")
        .timeout(Duration::from_secs(5))
}

async fn get_seed(client: &Client, tmdb_id: u32) -> Result<String> {
    let response = api_request(client, format!("{API}/seed?mediaId={tmdb_id}"))
        .send()
        .await
        .context("Movy seed request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("Movy seed HTTP {}", status.as_u16());
    }
    let parsed: SeedResponse = response.json().await.context("Movy seed was not JSON")?;
    if parsed.seed.is_empty() || parsed.seed.len() > 512 {
        bail!("Movy returned an invalid seed");
    }
    Ok(parsed.seed)
}

fn query_params(title: &Title) -> Vec<(&'static str, String)> {
    let mut params: Vec<(&'static str, String)> = Vec::with_capacity(10);
    if let Some(name) = &title.name {
        params.push(("title", name.clone()));
    }
    params.push((
        "mediaType",
        title.request.media_type.provider_path().to_owned(),
    ));
    if let Some(year) = title.year {
        params.push(("year", year.to_string()));
    }
    let (season, episode) = match title.request.media_type {
        crate::types::MediaType::Series => (
            title.request.season.unwrap_or(1),
            title.request.episode.unwrap_or(1),
        ),
        crate::types::MediaType::Movie => (1, 1),
    };
    let total = match title.request.media_type {
        crate::types::MediaType::Series => title.total_seasons.unwrap_or(0),
        crate::types::MediaType::Movie => 0,
    };
    params.push(("totalSeasons", total.to_string()));
    params.push(("episodeId", episode.to_string()));
    params.push(("seasonId", season.to_string()));
    params.push(("tmdbId", title.tmdb_id.to_string()));
    if let Some(imdb) = &title.imdb_id {
        params.push(("imdbId", imdb.clone()));
    }
    params.push(("enc", "2".to_owned()));
    params
}

async fn fetch_server(
    client: &Client,
    server: &'static str,
    params: &[(&'static str, String)],
    tmdb_id: u32,
    mut seed: String,
) -> Result<MovyPayload> {
    for attempt in 0..2 {
        let url = format!("{API}/{server}/sources");
        let mut query = params.to_vec();
        query.push(("seed", seed.clone()));
        let response = api_request(client, url)
            .query(&query)
            .send()
            .await
            .with_context(|| format!("Movy {server} request failed"))?;
        let status = response.status();
        if status.as_u16() == 401 && attempt == 0 {
            seed = get_seed(client, tmdb_id).await?;
            continue;
        }
        if !status.is_success() {
            bail!("Movy {server} HTTP {}", status.as_u16());
        }
        let body = response
            .text()
            .await
            .with_context(|| format!("Movy {server} body failed"))?;
        let plain = decode_sources(&body, &seed, tmdb_id)
            .with_context(|| format!("Movy {server} decode failed"))?;
        let payload: MovyPayload = serde_json::from_str(&plain)
            .with_context(|| format!("Movy {server} returned invalid JSON"))?;
        return Ok(payload);
    }
    bail!("Movy {server} was still unauthorized after refreshing the seed")
}

fn numeric_quality(raw: &str) -> u32 {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("2160") || lower.contains("4k") || lower.contains("uhd") {
        return 2160;
    }
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().unwrap_or(0)
}

fn candidates_from_payload(payload: MovyPayload) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    let headers_referer = Some(SITE.to_owned());
    if let Some(playlist) = payload
        .playlist
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
    {
        candidates.push(Candidate {
            provider: "Movy",
            url: playlist,
            agent: Agent::Movy,
            referer: headers_referer.clone(),
            direct: DirectMode::NativeHeaders,
            quality_hint: None,
        });
    }
    if candidates.is_empty() {
        if let Some(best) = payload
            .sources
            .into_iter()
            .filter(|s| s.url.starts_with("http://") || s.url.starts_with("https://"))
            .max_by_key(|s| numeric_quality(&s.quality))
        {
            candidates.push(Candidate {
                provider: "Movy",
                url: best.url,
                agent: Agent::Movy,
                referer: headers_referer,
                direct: DirectMode::NativeHeaders,
                quality_hint: None,
            });
        }
    }
    candidates
}

/// Discover Movy candidates. Missing metadata or a blocked provider produces
/// an empty list rather than failing the whole engine request.
pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    if title.name.as_deref().is_none_or(str::is_empty) {
        return Vec::new();
    }
    let seed = match get_seed(client, title.tmdb_id).await {
        Ok(seed) => seed,
        Err(err) => {
            tracing::debug!(target: "play_engine::movy", reason = %err, "Movy seed unavailable");
            return Vec::new();
        }
    };
    let params = query_params(title);

    let (first, second) = tokio::join!(
        fetch_server(client, PRIMARY[0], &params, title.tmdb_id, seed.clone()),
        fetch_server(client, PRIMARY[1], &params, title.tmdb_id, seed.clone())
    );
    let mut candidates = Vec::new();
    for (server, result) in [(PRIMARY[0], first), (PRIMARY[1], second)] {
        match result {
            Ok(payload) => candidates.extend(candidates_from_payload(payload)),
            Err(err) => {
                tracing::debug!(target: "play_engine::movy", server, reason = %err, "Movy mirror unavailable")
            }
        }
    }
    if !candidates.is_empty() {
        return dedupe_candidates(candidates);
    }

    // Same fallback idea as the reference: only walk extra original-audio
    // mirrors when both primary mirrors failed to yield a candidate.
    let (a, b, c) = tokio::join!(
        fetch_server(client, FALLBACK[0], &params, title.tmdb_id, seed.clone()),
        fetch_server(client, FALLBACK[1], &params, title.tmdb_id, seed.clone()),
        fetch_server(client, FALLBACK[2], &params, title.tmdb_id, seed)
    );
    for (server, result) in [(FALLBACK[0], a), (FALLBACK[1], b), (FALLBACK[2], c)] {
        match result {
            Ok(payload) => candidates.extend(candidates_from_payload(payload)),
            Err(err) => {
                tracing::debug!(target: "play_engine::movy", server, reason = %err, "Movy fallback unavailable")
            }
        }
    }
    dedupe_candidates(candidates)
}

fn dedupe_candidates(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.url.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// mvm1 decoder
// ---------------------------------------------------------------------------

fn mix(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^ (x >> 16)
}

fn rotl(x: u32, r: u32) -> u32 {
    x.rotate_left(r & 31)
}

fn fnv1a(s: &str) -> u32 {
    let mut a = 0x811c_9dc5u32;
    for byte in s.as_bytes() {
        a = (a ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
    }
    a
}

struct KeyState {
    slots: [u32; 61],
    used: [bool; 61],
    acc: u32,
}

fn init_state(seed: &str, media_id: u32) -> KeyState {
    let mixed_fnvb = mix(fnv1a(seed));
    let mixed_id = mix(media_id ^ 0x9e37_79b9_u32);
    let mut n = mix(mixed_fnvb ^ mixed_id);
    let mut slots = [0u32; 61];
    let mut used = [false; 61];
    const SHA_FRAGMENT: [u32; 16] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
    ];
    for e in 0..8usize {
        // The upstream generator takes the arithmetic branch when e*(e+1) is
        // even, which is true for every integer e. The other branch is kept
        // only as protocol documentation.
        if (e * (e + 1)) & 1 == 0 {
            let a = (n % 61) as usize;
            n = rotl(n.wrapping_add(0x9e37_79b9), 7 + (7 & e as u32));
            slots[a] = n ^ mix(n);
            used[a] = true;
            n = mix(n.wrapping_add(a as u32));
        } else {
            slots[e] = SHA_FRAGMENT[15 & e];
            used[e] = true;
        }
    }
    KeyState {
        slots,
        used,
        acc: mix(0xa5a5_a5a5 ^ n),
    }
}

fn decode_payload(encrypted: &str, seed: &str, media_id: u32) -> Result<Vec<u8>> {
    let trimmed = encrypted.trim().trim_end_matches('=');
    if trimmed.is_empty() {
        bail!("empty encrypted payload");
    }
    let mut data = URL_SAFE_NO_PAD
        .decode(trimmed)
        .context("encrypted payload is not base64url")?;
    if data.len() < 4 {
        bail!("encrypted payload is too short");
    }
    let mut state = init_state(seed, media_id);
    let mut counter: u32 = 0;
    let mut pos = 0usize;
    while pos < data.len() {
        let d = (state.acc % 61) as usize;
        let acc = state.acc;
        let r = state.slots[d];
        let cc = 0x9e37_79b9u32.wrapping_mul(counter.wrapping_add(1));
        let nn = r ^ cc;
        let b = if state.used[d] { acc | nn } else { acc ^ nn };
        state.acc = mix((rotl(b.wrapping_add(acc), 31 & d as u32)
            ^ rotl(acc, 31 & (7u32.wrapping_mul(d as u32))))
        .wrapping_add(0x9e37_79b9));
        state.slots[d] = state.acc;
        state.used[d] = true;
        counter = counter.wrapping_add(1);
        let word = state.acc.to_le_bytes();
        for byte in word {
            if pos >= data.len() {
                break;
            }
            data[pos] ^= byte;
            pos += 1;
        }
    }
    if &data[..4] != b"mvm1" {
        bail!("bad mvm1 magic");
    }
    Ok(data[4..].to_vec())
}

/// Decrypt and decode an encrypted Movy source response. Kept public for tests
/// and for anyone verifying the protocol independently.
pub fn decode_sources(encrypted: &str, seed: &str, media_id: u32) -> Result<String> {
    let bytes = decode_payload(encrypted, seed, media_id)?;
    String::from_utf8(bytes).map_err(|_| anyhow!("decoded Movy payload is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_captured_v2_payload_exactly() {
        let plain = decode_sources(
            include_str!("../../tests/fixtures/movy_sources.enc"),
            "59916201.n54WY9oVEKgOYtMJwAv_PZ",
            578,
        )
        .unwrap();
        assert_eq!(
            plain,
            include_str!("../../tests/fixtures/movy_sources.json")
        );
        let parsed: MovyPayload = serde_json::from_str(&plain).unwrap();
        assert!(parsed.playlist.unwrap().starts_with("https://"));
        assert!(!parsed.sources.is_empty());
    }

    #[test]
    fn decoder_rejects_wrong_key_and_garbage() {
        let enc = include_str!("../../tests/fixtures/movy_sources.enc");
        assert!(decode_sources(enc, "59916201.wrong-seed", 578).is_err());
        assert!(decode_sources(enc, "59916201.n54WY9oVEKgOYtMJwAv_PZ", 1396).is_err());
        assert!(decode_sources("not base64 !!!", "seed", 578).is_err());
        assert!(decode_sources("AAAA", "seed", 578).is_err());
    }

    #[test]
    fn prefers_largest_source_when_playlist_missing() {
        let payload = MovyPayload {
            playlist: None,
            sources: vec![
                MovySource {
                    url: "https://cdn.example/720.m3u8".into(),
                    quality: "720p".into(),
                },
                MovySource {
                    url: "https://cdn.example/2160.m3u8".into(),
                    quality: "4K".into(),
                },
                MovySource {
                    url: "https://cdn.example/1080.m3u8".into(),
                    quality: "1080p".into(),
                },
            ],
        };
        let got = candidates_from_payload(payload);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].url, "https://cdn.example/2160.m3u8");
        assert_eq!(got[0].agent, Agent::Movy);
    }

    #[test]
    fn query_includes_episode_and_original_ids() {
        let title = Title {
            request: crate::types::RequestKey {
                media_type: crate::types::MediaType::Series,
                base_id: "tt0944947".into(),
                season: Some(2),
                episode: Some(9),
            },
            tmdb_id: 1399,
            imdb_id: Some("tt0944947".into()),
            name: Some("Game of Thrones".into()),
            year: Some(2011),
            total_seasons: Some(8),
        };
        let q = query_params(&title);
        assert!(q.contains(&("mediaType", "tv".into())));
        assert!(q.contains(&("seasonId", "2".into())));
        assert!(q.contains(&("episodeId", "9".into())));
        assert!(q.contains(&("totalSeasons", "8".into())));
        assert!(q.contains(&("tmdbId", "1399".into())));
        assert!(q.contains(&("enc", "2".into())));
    }
}
