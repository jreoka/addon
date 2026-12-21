//! Miruro (`miruro.cx`) anime catalogue and multi-CDN HLS resolver.
//!
//! Miruro is an anime metadata aggregator. Its server-rendered search results
//! carry IMDb/TMDb/MAL/AniList ids, and each watch page exposes the available
//! sub/soft-sub/dub tracks, CDN mirrors, stream URLs and required request
//! headers. We map Play's TMDb/IMDb ids to the right title/season, choose
//! the requested episode, and emit only the raw HLS candidates to the normal
//! validator. Play's relay supplies the per-CDN Referer/Origin headers and
//! normalizes disguised TS segment names (e.g. `.png`/`.jpg`/`.txt`).

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use reqwest::{
    header::{ACCEPT, ACCEPT_LANGUAGE},
    Client, StatusCode, Url,
};
use serde_json::Value;

use crate::{
    js_literal,
    proxy::{validate_url_syntax, with_upstream_headers},
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const MIRURO: &str = "https://miruro.cx";
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CANDIDATES: usize = 8;

#[derive(Debug, Clone)]
struct Show {
    id: String,
    format: String,
    status: String,
    episode_count: Option<u32>,
    season_year: Option<u32>,
    popularity: u64,
    imdb: Vec<String>,
    tmdb_tv: Vec<String>,
    tmdb_movie: Vec<String>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn unsigned(value: Option<&Value>) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

impl Show {
    fn from_value(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.trim();
        if id.is_empty() {
            return None;
        }
        let external = value.get("external_ids");
        let field = |name: &str| external.and_then(|e| e.get(name));
        Some(Self {
            id: id.to_owned(),
            format: value.get("format")?.as_str()?.to_owned(),
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            episode_count: unsigned(value.get("episode_count")),
            season_year: unsigned(value.get("season_year")),
            popularity: value.get("popularity").and_then(Value::as_u64).unwrap_or(0),
            imdb: strings(field("imdb")),
            tmdb_tv: strings(field("tmdb_tv")),
            tmdb_movie: strings(field("tmdb_movie")),
        })
    }
}

fn parse_search_page(html: &str) -> Result<Vec<Show>> {
    let marker = "items:[";
    let offset = html
        .find(marker)
        .ok_or_else(|| anyhow!("Miruro search page had no result list"))?
        + marker.len()
        - 1;
    let root = js_literal::parse_prefix(&html[offset..]).map_err(anyhow::Error::msg)?;
    let items = root
        .as_array()
        .ok_or_else(|| anyhow!("Miruro result list was not an array"))?;
    Ok(items.iter().filter_map(Show::from_value).collect())
}

/// Pick the Miruro catalogue entry for the requested title. TMDb season arcs
/// are separate AniList entries that often share the same show-level IMDb and
/// TMDb ids (e.g. Frieren S1/S2, Demon Slayer arcs), so released TV entries
/// with matching ids are ordered by season year and indexed by Play season.
fn pick_show(shows: &[Show], title: &Title) -> Option<Show> {
    let wanted_tmdb = title.tmdb_id.to_string();
    let wanted_imdb = title.imdb_id.as_deref().or_else(|| {
        title
            .request
            .base_id
            .starts_with("tt")
            .then_some(title.request.base_id.as_str())
    });
    match title.request.media_type {
        MediaType::Movie => {
            let is_movie = |show: &Show| show.format == "MOVIE";
            let mut matches: Vec<&Show> = shows
                .iter()
                .filter(|s| is_movie(s) && s.tmdb_movie.iter().any(|id| id == &wanted_tmdb))
                .collect();
            if matches.is_empty() {
                matches = shows
                    .iter()
                    .filter(|s| {
                        is_movie(s)
                            && wanted_imdb.is_some_and(|imdb| s.imdb.iter().any(|id| id == imdb))
                    })
                    .collect();
            }
            matches.sort_by(|a, b| {
                b.popularity
                    .cmp(&a.popularity)
                    .then_with(|| a.season_year.cmp(&b.season_year))
            });
            matches.first().map(|show| (*show).clone())
        }
        MediaType::Series => {
            let is_series = |show: &Show| matches!(show.format.as_str(), "TV" | "TV_SHORT" | "ONA");
            let by_tmdb: Vec<&Show> = shows
                .iter()
                .filter(|s| is_series(s) && s.tmdb_tv.iter().any(|id| id == &wanted_tmdb))
                .collect();
            let mut matches = if by_tmdb.is_empty() {
                shows
                    .iter()
                    .filter(|s| {
                        is_series(s)
                            && wanted_imdb.is_some_and(|imdb| s.imdb.iter().any(|id| id == imdb))
                    })
                    .collect()
            } else {
                by_tmdb
            };
            matches.retain(|s| s.status != "NOT_YET_RELEASED" && s.episode_count != Some(0));
            if matches.is_empty() {
                return None;
            }
            matches.sort_by_key(|s| {
                (
                    s.season_year.unwrap_or(u32::MAX),
                    s.episode_count.unwrap_or(u32::MAX),
                    std::cmp::Reverse(s.popularity),
                    s.id.clone(),
                )
            });
            matches.dedup_by(|a, b| a.id == b.id);
            let requested = title.request.season.unwrap_or(1).max(1);
            if matches.len() == 1 {
                // A single long-running catalogue entry is used for every
                // season; Miruro's episode list is the authority for numbers.
                return matches.first().map(|show| (*show).clone());
            }
            matches
                .get(requested.saturating_sub(1) as usize)
                .map(|show| (*show).clone())
        }
    }
}

fn candidate_queries(name: &str) -> Vec<String> {
    let mut queries = vec![name.trim().to_owned()];
    if let Some((base, _)) = name.split_once(':') {
        let base = base.trim();
        if base.len() >= 2 && !queries.iter().any(|q| q == base) {
            queries.push(base.to_owned());
        }
    }
    queries.retain(|q| !q.is_empty());
    queries.truncate(2);
    queries
}

async fn fetch_page(client: &Client, mut url: Url, timeout_secs: u64) -> Result<String> {
    // Watch pages canonicalize `/watch/{id}/x?ep=N` with a 301 to their slug.
    // Follow only HTTPS redirects that stay on Miruro's fixed host.
    let mut hops = 0;
    let response = loop {
        let request = with_upstream_headers(
            client.get(url.clone()),
            Agent::Chrome,
            Some("https://miruro.cx/"),
        )
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .timeout(Duration::from_secs(timeout_secs));
        let response = request
            .send()
            .await
            .map_err(|_| anyhow!("Miruro request failed"))?;
        if !matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            break response;
        }
        hops += 1;
        if hops > 3 {
            bail!("too many Miruro redirects");
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("Miruro redirect without location"))?;
        let next = url
            .join(location)
            .map_err(|_| anyhow!("Miruro redirect target was invalid"))?;
        if next.scheme() != "https" || next.host_str() != Some("miruro.cx") {
            bail!("Miruro redirected to an unexpected origin");
        }
        url = next;
    };
    if !response.status().is_success() {
        bail!("Miruro HTTP {}", response.status().as_u16());
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_PAGE_BYTES as u64)
    {
        bail!("Miruro page exceeded size limit");
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| anyhow!("Miruro response body failed"))?;
    if bytes.len() > MAX_PAGE_BYTES {
        bail!("Miruro page exceeded size limit");
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| anyhow!("Miruro page was not UTF-8"))
}

async fn search(client: &Client, query: &str) -> Result<Vec<Show>> {
    let mut url = Url::parse(&format!("{MIRURO}/search"))?;
    url.query_pairs_mut().append_pair("q", query);
    let html = fetch_page(client, url, 4).await?;
    parse_search_page(&html)
}

async fn watch(client: &Client, show_id: &str, episode: u32) -> Result<String> {
    // IDs come from Miruro's own search JSON and are restricted to URL-safe
    // characters before interpolation; no caller-controlled path is accepted.
    if show_id.is_empty()
        || show_id.len() > 128
        || !show_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid Miruro show id");
    }
    let mut url = Url::parse(&format!("{MIRURO}/watch/{show_id}/x"))?;
    url.query_pairs_mut()
        .append_pair("ep", &episode.to_string());
    fetch_page(client, url, 5).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stream {
    track: String,
    provider: String,
    server: String,
    url: String,
    agent: Agent,
    referer: String,
}

fn parse_streams(html: &str) -> Result<Vec<Stream>> {
    let marker = "tracks:[";
    let offset = html
        .find(marker)
        .ok_or_else(|| anyhow!("Miruro watch page had no tracks"))?
        + marker.len()
        - 1;
    let root = js_literal::parse_prefix(&html[offset..]).map_err(anyhow::Error::msg)?;
    let tracks = root
        .as_array()
        .ok_or_else(|| anyhow!("Miruro tracks were not an array"))?;
    let mut found = Vec::new();
    for track in tracks {
        let Some(track_name) = track.get("track").and_then(Value::as_str) else {
            continue;
        };
        let Some(providers) = track.get("providers").and_then(Value::as_array) else {
            continue;
        };
        for provider in providers {
            let Some(provider_name) = provider.get("provider").and_then(Value::as_str) else {
                continue;
            };
            let Some(servers) = provider.get("servers").and_then(Value::as_array) else {
                continue;
            };
            for server in servers {
                let headers = server.get("headers");
                let Some(referer) = headers
                    .and_then(|h| h.get("Referer"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let origin = headers
                    .and_then(|h| h.get("Origin"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                // Only emit profiles the relay implements. Sun uses its
                // player Origin; Bee/Hop need only their Referer.
                let agent = match origin {
                    None => match provider_name {
                        "bee" | "hop" => Agent::Chrome,
                        _ => continue,
                    },
                    Some(o) if provider_name == "sun" && o == "https://ultracloud.cc" => {
                        Agent::MiruroSun
                    }
                    Some(_) => continue,
                };
                let Some(streams) = server.get("streams").and_then(Value::as_array) else {
                    continue;
                };
                for stream in streams {
                    if stream.get("format").and_then(Value::as_str) != Some("hls") {
                        continue;
                    }
                    let Some(url) = stream.get("url").and_then(Value::as_str) else {
                        continue;
                    };
                    if !(url.starts_with("https://") || url.starts_with("http://"))
                        || validate_url_syntax(url).is_err()
                    {
                        continue;
                    }
                    found.push(Stream {
                        track: track_name.to_owned(),
                        provider: provider_name.to_owned(),
                        server: server
                            .get("server")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        url: url.to_owned(),
                        agent,
                        referer: referer.to_owned(),
                    });
                }
            }
        }
    }
    Ok(found)
}

fn backend_label(provider: &str) -> Option<&'static str> {
    match provider {
        "sun" => Some("Miruro Sun"),
        "bee" => Some("Miruro Bee"),
        "hop" => Some("Miruro Hop"),
        _ => None,
    }
}

fn track_rank(track: &str) -> u8 {
    match track {
        // Japanese audio with English subtitles is the usual anime default.
        "sub" => 0,
        // Soft-sub/original-language tracks are the broad fallback.
        "ssub" => 1,
        "dub" => 2,
        _ => 3,
    }
}

fn select_candidates(streams: Vec<Stream>) -> Vec<Candidate> {
    let mut streams: Vec<Stream> = streams
        .into_iter()
        // Hop advertises high bitrate variants, but its first media segment
        // currently returns 403 to ExoPlayer/Android while later segments
        // succeed. Prefer Sun/Bee, whose segments play from the opening frame.
        .filter(|s| backend_label(&s.provider).is_some() && s.provider != "hop")
        .collect();
    streams.sort_by_key(|s| {
        (
            track_rank(&s.track),
            match s.provider.as_str() {
                "sun" => 0,
                "bee" => 1,
                _ => 2,
            },
            s.server.clone(),
            s.url.clone(),
        )
    });
    let mut seen_urls = std::collections::HashSet::new();
    let mut per_backend = std::collections::HashMap::<String, usize>::new();
    let mut candidates = Vec::new();
    for stream in streams {
        if !seen_urls.insert(stream.url.clone()) {
            continue;
        }
        let used = per_backend.entry(stream.provider.clone()).or_default();
        // Two mirrors per backend is enough redundancy without crowding the
        // resolver's bounded candidate pool.
        if *used >= 2 {
            continue;
        }
        *used += 1;
        if let Some(provider) = backend_label(&stream.provider) {
            candidates.push(Candidate {
                provider,
                url: stream.url,
                agent: stream.agent,
                referer: Some(stream.referer),
                direct: DirectMode::ProxyOnly,
                quality_hint: None,
            });
            if candidates.len() >= MAX_CANDIDATES {
                break;
            }
        }
    }
    candidates
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Vec<Candidate>> {
    let Some(name) = title.name.as_deref().filter(|n| !n.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    let mut selected = None;
    for query in candidate_queries(name) {
        let shows = search(client, &query).await?;
        if let Some(show) = pick_show(&shows, title) {
            selected = Some(show);
            break;
        }
    }
    let Some(show) = selected else {
        return Ok(Vec::new());
    };
    let episode = match title.request.media_type {
        MediaType::Movie => 1,
        MediaType::Series => title.request.episode.unwrap_or(1),
    };
    let html = watch(client, &show.id, episode).await?;
    let streams = parse_streams(&html)?;
    let candidates = select_candidates(streams);
    tracing::debug!(
        target: "play_engine::miruro",
        format = %show.format,
        year = show.season_year,
        episode,
        candidates = candidates.len(),
        "Miruro mapped title"
    );
    Ok(candidates)
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(candidates) => candidates,
        Err(err) => {
            tracing::debug!(target: "play_engine::miruro", reason = %err, "Miruro unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RequestKey;

    fn title(media_type: MediaType, tmdb_id: u32, imdb: &str, season: Option<u32>) -> Title {
        Title {
            request: RequestKey {
                media_type,
                base_id: imdb.to_owned(),
                season,
                episode: Some(1),
            },
            tmdb_id,
            imdb_id: Some(imdb.to_owned()),
            name: Some("Frieren".into()),
            year: Some(2023),
            total_seasons: None,
        }
    }

    fn show(id: &str, year: u32, eps: u32, tmdb: &str, format: &str, status: &str) -> Show {
        Show {
            id: id.into(),
            format: format.into(),
            status: status.into(),
            episode_count: Some(eps),
            season_year: Some(year),
            popularity: 100,
            imdb: vec!["tt22248376".into()],
            tmdb_tv: vec![tmdb.into()],
            tmdb_movie: vec![],
        }
    }

    #[test]
    fn parses_search_ids_and_titles_into_shows() {
        // Miruro streams unquoted JS object literals inside its RSC payload.
        let page = r##"<html>self.__next_f.push([1,"x:{data:{mode:"anime",items:[{id:"wHW",external_ids:{mal:["52991"],imdb:["tt22248376"],tmdb_tv:["209867"],anilist:["154587"]},title:{romaji:"Sousou no Frieren",english:"Frieren: Beyond Journey’s End"},format:"TV",status:"FINISHED",episode_count:28,season_year:2023,popularity:484973,is_adult:false}],entityItems:{}}"])</html>"##;
        let shows = parse_search_page(page).unwrap();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].id, "wHW");
        assert_eq!(shows[0].tmdb_tv, vec!["209867"]);
        assert_eq!(shows[0].imdb, vec!["tt22248376"]);
        assert_eq!(shows[0].season_year, Some(2023));
    }

    #[test]
    fn maps_seasons_in_release_order_and_ignores_future_entries() {
        let shows = vec![
            show("s3", 2027, 10, "209867", "TV", "NOT_YET_RELEASED"),
            show("s2", 2026, 10, "209867", "TV", "FINISHED"),
            show("s1", 2023, 28, "209867", "TV", "FINISHED"),
            Show {
                id: "unrelated".into(),
                format: "MOVIE".into(),
                status: "FINISHED".into(),
                episode_count: Some(1),
                season_year: Some(2023),
                popularity: 9,
                imdb: vec!["tt22248376".into()],
                tmdb_tv: vec![],
                tmdb_movie: vec!["209867".into()],
            },
        ];
        let first = pick_show(
            &shows,
            &title(MediaType::Series, 209867, "tt22248376", Some(1)),
        )
        .unwrap();
        assert_eq!(first.id, "s1");
        let second = pick_show(
            &shows,
            &title(MediaType::Series, 209867, "tt22248376", Some(2)),
        )
        .unwrap();
        assert_eq!(second.id, "s2");
        assert!(pick_show(
            &shows,
            &title(MediaType::Series, 209867, "tt22248376", Some(3))
        )
        .is_none());
        let movie =
            pick_show(&shows, &title(MediaType::Movie, 209867, "tt22248376", None)).unwrap();
        assert_eq!(movie.id, "unrelated");
        assert!(pick_show(&shows, &title(MediaType::Series, 1, "tt0000001", Some(1))).is_none());
    }

    #[test]
    fn extracts_hls_with_provider_specific_headers_and_prefers_sub_then_ssub() {
        let html = r#"noise tracks:[{track:"dub",providers:[{provider:"hop",servers:[{server:"H",headers:{Referer:"https://krussdomi.com/"},streams:[{url:"https://dub.example/master.m3u8",format:"hls"}]}]}]},{track:"ssub",providers:[{provider:"bee",servers:[{server:"B",headers:{Referer:"https://megaplay.buzz/"},streams:[{url:"https://bee.example/index.m3u8",format:"hls"},{url:"https://bee.example/sub.vtt",format:"vtt"}]}]},{provider:"sun",servers:[{server:"S",headers:{Origin:"https://ultracloud.cc",Referer:"https://ultracloud.cc/"},streams:[{url:"https://sun.example/master.m3u8",format:"hls"}]}]}]},{track:"sub",providers:[{provider:"sun",servers:[{server:"S2",headers:{Origin:"https://ultracloud.cc",Referer:"https://ultracloud.cc/"},streams:[{url:"https://sun.example/sub.m3u8",format:"hls"}]}]}]}],config:{}}"#;
        let streams = parse_streams(html).unwrap();
        assert_eq!(streams.len(), 4);
        let candidates = select_candidates(streams);
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].provider, "Miruro Sun");
        assert_eq!(candidates[0].url, "https://sun.example/sub.m3u8");
        assert_eq!(candidates[0].agent, Agent::MiruroSun);
        assert_eq!(candidates[1].provider, "Miruro Sun");
        assert_eq!(candidates[1].url, "https://sun.example/master.m3u8");
        assert_eq!(candidates[2].provider, "Miruro Bee");
        assert_eq!(candidates[2].agent, Agent::Chrome);
        assert_eq!(
            candidates[2].referer.as_deref(),
            Some("https://megaplay.buzz/")
        );
        assert!(candidates.iter().all(|c| c.direct == DirectMode::ProxyOnly));
    }
}
