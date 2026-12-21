use std::{
    collections::{HashMap, HashSet},
    io::Read,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use flate2::read::GzDecoder;
use moka::future::Cache;
use regex::Regex;
use reqwest::{Client, Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    proxy::{fetch_follow, read_limited},
    types::{Agent, MediaType, RequestKey},
};

const MAX_SUBTITLE_DECOMPRESSED_BYTES: usize = 24 * 1024 * 1024;
static CLEAN_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\s]+").expect("valid title regex"));
static EXPLICIT_EP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)S(\d{1,2})E(?:P)?0*(\d{1,3})").expect("valid episode regex"));
static STANDALONE_EP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s._-])-\s*0*(\d{1,3})(?:\s|[._]|$)").expect("valid episode regex")
});

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub id: String,
    pub language: String,
    pub url: String,
    pub format: String,
    pub source: String,
    pub forced: bool,
    pub sdh: bool,
    pub score: i32,
}

#[derive(Clone)]
struct CachedSubs {
    tracks: Vec<SubtitleTrack>,
    valid_until: Instant,
}

#[derive(Clone)]
pub struct SubtitleAggregator {
    http: Client,
    cache: Cache<String, CachedSubs>,
}

impl SubtitleAggregator {
    pub fn new(http: Client) -> Self {
        let cache = Cache::builder()
            .max_capacity(256)
            .time_to_live(Duration::from_secs(1800))
            .build();
        Self { http, cache }
    }

    pub async fn aggregate(&self, key: &RequestKey, title_hint: Option<&str>) -> Vec<SubtitleTrack> {
        let cache_key = format!("{}:{}", key.cache_key(), title_hint.unwrap_or(""));
        if let Some(cached) = self.cache.get(&cache_key).await {
            if cached.valid_until > Instant::now() {
                return cached.tracks;
            }
        }
        let mut tracks = fetch_opensubtitles_v3(&self.http, key).await;
        if !tracks.iter().any(|t| t.language == "eng" && !t.forced) {
            tracks.extend(fetch_opensubtitles_rest(&self.http, key, title_hint).await);
        }
        let merged = dedup_and_rank(tracks);
        let ttl = if merged.is_empty() { 120 } else { 1800 };
        self.cache
            .insert(
                cache_key,
                CachedSubs {
                    tracks: merged.clone(),
                    valid_until: Instant::now() + Duration::from_secs(ttl),
                },
            )
            .await;
        merged
    }
}

pub fn decode_gzip_if_needed(raw: &[u8]) -> Result<Vec<u8>> {
    let mut body = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut decoded =
            Vec::with_capacity(raw.len().saturating_mul(4).min(MAX_SUBTITLE_DECOMPRESSED_BYTES * 2));
        GzDecoder::new(raw)
            .take(MAX_SUBTITLE_DECOMPRESSED_BYTES as u64 + 1)
            .read_to_end(&mut decoded)?;
        if decoded.len() > MAX_SUBTITLE_DECOMPRESSED_BYTES {
            bail!("subtitle exceeds size limit");
        }
        decoded
    } else {
        raw.to_vec()
    };
    if body.starts_with(&[0xEF, 0xBB, 0xBF]) {
        body.drain(..3);
    }
    Ok(body)
}

pub fn canonical_lang(raw: &str) -> String {
    let clean = raw.to_lowercase().trim().replace('_', "-");
    if clean.is_empty() || clean.contains("non-english") || clean.contains("non english") {
        return String::new();
    }
    if matches!(
        clean.as_str(),
        "en" | "eng"
            | "english"
            | "en-us"
            | "en-gb"
            | "en-ca"
            | "en-au"
            | "en-nz"
            | "en-ie"
            | "en-in"
    ) || clean.starts_with("en-")
        || clean.starts_with("eng-")
        || clean.starts_with("english ")
    {
        return "eng".to_owned();
    }
    let head = clean.split(['-', ' ', '(']).next().unwrap_or("");
    match head {
        "en" | "eng" | "english" => "eng",
        "es" | "spa" | "spanish" => "spa",
        "fr" | "fre" | "fra" | "french" => "fra",
        "de" | "ger" | "deu" | "german" => "deu",
        "it" | "ita" | "italian" => "ita",
        "pt" | "por" | "pob" | "portuguese" => "por",
        "ru" | "rus" | "russian" => "rus",
        "ja" | "jpn" | "japanese" => "jpn",
        "ko" | "kor" | "korean" => "kor",
        "zh" | "chi" | "zho" | "chinese" => "zho",
        "ar" | "ara" | "arabic" => "ara",
        "nl" | "dut" | "nld" | "dutch" => "nld",
        "pl" | "pol" | "polish" => "pol",
        "tr" | "tur" | "turkish" => "tur",
        "sv" | "swe" | "swedish" => "swe",
        "no" | "nor" | "norwegian" => "nor",
        "da" | "dan" | "danish" => "dan",
        "fi" | "fin" | "finnish" => "fin",
        "hi" | "hin" | "hindi" => "hin",
        "uk" | "ukr" | "ukrainian" => "ukr",
        "he" | "heb" | "hebrew" => "heb",
        "th" | "tha" | "thai" => "tha",
        "vi" | "vie" | "vietnamese" => "vie",
        "id" | "ind" | "indonesian" => "ind",
        "cs" | "cze" | "ces" | "czech" => "ces",
        "el" | "gre" | "ell" | "greek" => "ell",
        "hu" | "hun" | "hungarian" => "hun",
        "ro" | "rum" | "ron" | "romanian" => "ron",
        other => other,
    }
    .to_owned()
}

fn format_for_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or("").to_lowercase();
    if base.ends_with(".vtt") {
        "vtt".to_owned()
    } else if base.ends_with(".ass") {
        "ass".to_owned()
    } else if base.ends_with(".ssa") {
        "ssa".to_owned()
    } else {
        "srt".to_owned()
    }
}

fn detect_flags(meta: &str) -> (bool, bool) {
    let lower = meta.to_lowercase();
    let forced = lower.contains("forced")
        || lower.contains("signs & songs")
        || lower.contains("signs and songs")
        || lower.contains("signs only")
        || lower.contains("songs only");
    let sdh = lower.contains("sdh")
        || lower.contains("hearing impaired")
        || lower.contains("[cc]")
        || lower.contains(" cc");
    (forced, sdh)
}

fn score_track(lang: &str, raw: &str, forced: bool, sdh: bool, source: &str) -> i32 {
    let mut score = if lang == "eng" { 100 } else { 40 };
    if forced {
        score -= 45;
    }
    if sdh {
        score -= 12;
    }
    let lower = raw.to_lowercase();
    if lower.contains("en-us") || lower.contains("en_us") {
        score += 4;
    }
    if lower.contains("director's cut")
        || lower.contains("directors cut")
        || lower.contains("extended")
        || lower.contains("unrated")
        || lower.contains("recap")
        || lower.contains("re-edit")
        || lower.contains("ova")
        || lower.contains("special")
    {
        score -= 18;
    }
    if source == "opensubtitles-v3" {
        score += 6;
    }
    score
}

pub fn title_variants(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<String>, s: String| {
        let trimmed = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.len() >= 2 && !out.iter().any(|x| x.eq_ignore_ascii_case(&trimmed)) {
            out.push(trimmed);
        }
    };
    push(&mut out, CLEAN_TITLE_RE.replace_all(raw, " ").into_owned());
    let head = raw.split([':', '–', '—']).next().unwrap_or(raw);
    push(&mut out, CLEAN_TITLE_RE.replace_all(head, " ").into_owned());
    let lower = raw.to_lowercase();
    if lower.contains("re:zero") || lower.contains("re zero") || lower.contains("rezero") {
        push(&mut out, "Re Zero".to_owned());
        push(&mut out, "ReZero".to_owned());
        push(
            &mut out,
            "Re ZERO Starting Life in Another World".to_owned(),
        );
    }
    out.truncate(5);
    out
}

fn dedup_and_rank(tracks: Vec<SubtitleTrack>) -> Vec<SubtitleTrack> {
    let mut seen_urls = HashSet::new();
    let mut by_lang: HashMap<String, Vec<SubtitleTrack>> = HashMap::new();
    for track in tracks {
        if track.language.is_empty() || !track.url.starts_with("https://") {
            continue;
        }
        if !seen_urls.insert(track.url.clone()) {
            continue;
        }
        by_lang.entry(track.language.clone()).or_default().push(track);
    }
    let mut merged = Vec::new();
    for (_lang, mut group) in by_lang {
        group.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        group.truncate(4);
        merged.extend(group);
    }
    merged.sort_by(|a, b| {
        let eng_a = i32::from(a.language != "eng");
        let eng_b = i32::from(b.language != "eng");
        eng_a
            .cmp(&eng_b)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.id.cmp(&b.id))
    });
    merged.truncate(36);
    merged
}

async fn get_json(client: &Client, url: Url) -> Option<Value> {
    let (_, res) = fetch_follow(
        client,
        Method::GET,
        url.as_str(),
        Agent::Chrome,
        None,
        None,
        Duration::from_secs(6),
    )
    .await
    .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let bytes = read_limited(res, 1024 * 1024, Duration::from_secs(6))
        .await
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn fetch_opensubtitles_v3(client: &Client, key: &RequestKey) -> Vec<SubtitleTrack> {
    let path = match (key.media_type, key.season, key.episode) {
        (MediaType::Series, Some(s), Some(e)) => format!("series/{}:{}:{}.json", key.base_id, s, e),
        _ => format!("movie/{}.json", key.base_id),
    };
    let Ok(url) = Url::parse(&format!("https://opensubtitles-v3.strem.io/subtitles/{path}")) else {
        return Vec::new();
    };
    let Some(json) = get_json(client, url).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(list) = json.get("subtitles").and_then(Value::as_array) {
        for item in list {
            let raw_lang = item.get("lang").and_then(Value::as_str).unwrap_or("");
            let lang = canonical_lang(raw_lang);
            let Some(sub_url) = item.get("url").and_then(Value::as_str) else {
                continue;
            };
            if lang.is_empty() || !sub_url.starts_with("https://") {
                continue;
            }
            let (forced, sdh) = detect_flags(&format!("{raw_lang} {sub_url}"));
            let score = score_track(&lang, raw_lang, forced, sdh, "opensubtitles-v3");
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(sub_url)
                .to_owned();
            out.push(SubtitleTrack {
                id: format!("os3-{id}"),
                language: lang,
                url: sub_url.to_owned(),
                format: format_for_url(sub_url),
                source: "opensubtitles-v3".to_owned(),
                forced,
                sdh,
                score,
            });
        }
    }
    out
}

pub fn matches_episode_row(row: &Value, season: u32, episode: u32) -> bool {
    let number = |name: &str| {
        row.get(name)
            .and_then(|v| {
                v.as_str()
                    .and_then(|x| x.parse::<u32>().ok())
                    .or_else(|| v.as_u64().map(|x| x as u32))
            })
            .unwrap_or(0)
    };
    let row_s = number("SeriesSeason");
    let row_e = number("SeriesEpisode");
    if row_e > 0 {
        return row_e == episode && (row_s == 0 || row_s == season);
    }
    let file_name = row.get("SubFileName").and_then(Value::as_str).unwrap_or("");
    let release_name = row
        .get("MovieReleaseName")
        .and_then(Value::as_str)
        .unwrap_or("");
    let meta = format!("{file_name} {release_name}");
    let matched = EXPLICIT_EP_RE
        .captures(&meta)
        .map(|c| {
            (
                c[1].parse::<u32>().unwrap_or(0),
                c[2].parse::<u32>().unwrap_or(0),
            )
        })
        .or_else(|| {
            STANDALONE_EP_RE
                .captures(file_name)
                .and_then(|c| c.get(1))
                .map(|m| (season, m.as_str().parse::<u32>().unwrap_or(0)))
        });
    matches!(matched, Some((s, e)) if e == episode && (s == 0 || s == season))
}

fn parse_opensubtitles_rest_rows(rows: &[Value], key: &RequestKey) -> Vec<SubtitleTrack> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows.iter().take(150) {
        let Some(dl) = row.get("SubDownloadLink").and_then(Value::as_str) else {
            continue;
        };
        let fmt = row
            .get("SubFormat")
            .and_then(Value::as_str)
            .unwrap_or("srt")
            .to_lowercase();
        if !dl.starts_with("https://")
            || !matches!(fmt.as_str(), "srt" | "vtt" | "ass" | "ssa")
            || !seen.insert(dl.to_owned())
        {
            continue;
        }
        if let (MediaType::Series, Some(season), Some(episode)) =
            (key.media_type, key.season, key.episode)
        {
            if !matches_episode_row(row, season, episode) {
                continue;
            }
        }
        let file_name = row.get("SubFileName").and_then(Value::as_str).unwrap_or("");
        let release_name = row
            .get("MovieReleaseName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let meta = format!("{file_name} {release_name}");
        let (forced, sdh) = detect_flags(&meta);
        let mut score = score_track("eng", &meta, forced, sdh, "opensubtitles-rest");
        if !forced && !sdh {
            score += 2;
        }
        let id = row
            .get("IDSubtitleFile")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| dl.to_owned());
        out.push(SubtitleTrack {
            id: format!("osr-{id}"),
            language: "eng".to_owned(),
            url: dl.to_owned(),
            format: fmt,
            source: "opensubtitles-rest".to_owned(),
            forced,
            sdh,
            score,
        });
    }
    out
}

async fn fetch_opensubtitles_rest(
    client: &Client,
    key: &RequestKey,
    title_name: Option<&str>,
) -> Vec<SubtitleTrack> {
    let search = |suffix: String| {
        let client = client.clone();
        async move {
            let url = Url::parse(&format!("https://rest.opensubtitles.org/search/{suffix}")).ok()?;
            get_json(&client, url).await?.as_array().cloned()
        }
    };

    if let Some(id) = key
        .base_id
        .strip_prefix("tt")
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
    {
        match (key.media_type, key.season, key.episode) {
            (MediaType::Series, Some(season), Some(episode)) => {
                let rows = search(format!(
                    "imdbid-{id}/season-{season}/episode-{episode}/sublanguageid-eng"
                ))
                .await
                .unwrap_or_default();
                let parsed = parse_opensubtitles_rest_rows(&rows, key);
                if !parsed.is_empty() {
                    return parsed;
                }
                let rows = search(format!("imdbid-{id}/sublanguageid-eng"))
                    .await
                    .unwrap_or_default();
                let parsed = parse_opensubtitles_rest_rows(&rows, key);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
            _ => {
                let rows = search(format!("imdbid-{id}/sublanguageid-eng"))
                    .await
                    .unwrap_or_default();
                let parsed = parse_opensubtitles_rest_rows(&rows, key);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }

    if let Some(name) = title_name {
        for variant in title_variants(name) {
            let encoded = url::form_urlencoded::byte_serialize(variant.as_bytes())
                .collect::<String>()
                .replace('+', "%20");
            if let Some(rows) = search(format!("query-{encoded}/sublanguageid-eng")).await {
                let parsed = parse_opensubtitles_rest_rows(&rows, key);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use flate2::{write::GzEncoder, Compression};
    use serde_json::json;
    use super::*;

    #[test]
    fn normalizes_english_tags_and_ranks_full_above_sdh_and_forced() {
        assert_eq!(canonical_lang("en-US"), "eng");
        assert_eq!(canonical_lang("English"), "eng");
        assert_eq!(canonical_lang("ara"), "ara");
        assert_eq!(canonical_lang("non-english"), "");
        let full = SubtitleTrack {
            id: "1".into(),
            language: "eng".into(),
            url: "https://sub.example/full.vtt".into(),
            format: "vtt".into(),
            source: "opensubtitles-v3".into(),
            forced: false,
            sdh: false,
            score: score_track("eng", "en-US", false, false, "opensubtitles-v3"),
        };
        let sdh = SubtitleTrack {
            id: "2".into(),
            language: "eng".into(),
            url: "https://sub.example/sdh.vtt".into(),
            format: "vtt".into(),
            source: "opensubtitles-rest".into(),
            forced: false,
            sdh: true,
            score: score_track("eng", "eng", false, true, "opensubtitles-rest"),
        };
        let forced = SubtitleTrack {
            id: "3".into(),
            language: "eng".into(),
            url: "https://sub.example/forced.vtt".into(),
            format: "vtt".into(),
            source: "opensubtitles-v3".into(),
            forced: true,
            sdh: false,
            score: score_track("eng", "eng", true, false, "opensubtitles-v3"),
        };
        let ara = SubtitleTrack {
            id: "4".into(),
            language: "ara".into(),
            url: "https://sub.example/ara.srt".into(),
            format: "srt".into(),
            source: "opensubtitles-v3".into(),
            forced: false,
            sdh: false,
            score: score_track("ara", "ara", false, false, "opensubtitles-v3"),
        };
        let ranked = dedup_and_rank(vec![ara, forced, sdh, full]);
        assert_eq!(ranked[0].id, "1");
        assert_eq!(ranked[1].id, "2");
        assert_eq!(ranked[2].id, "3");
        assert_eq!(ranked[3].language, "ara");
    }

    #[test]
    fn matches_anime_standalone_episode_numbers_and_rejects_wrong_episode() {
        let ep1 = json!({
            "SeriesSeason": "0",
            "SeriesEpisode": "0",
            "SubFileName": "HorribleSubs. Aho Girl - 01 .1080p.ass",
            "MovieReleaseName": "Aho Girl"
        });
        let ep2 = json!({
            "SeriesSeason": "0",
            "SeriesEpisode": "0",
            "SubFileName": "HorribleSubs. Aho Girl - 02 .1080p.ass",
            "MovieReleaseName": "Aho Girl"
        });
        assert!(matches_episode_row(&ep1, 1, 1));
        assert!(!matches_episode_row(&ep2, 1, 1));
        assert!(matches_episode_row(&ep2, 1, 2));

        let explicit = json!({
            "SeriesSeason": "0",
            "SeriesEpisode": "0",
            "SubFileName": "Show.Name.S01E03.1080p.srt",
            "MovieReleaseName": ""
        });
        assert!(matches_episode_row(&explicit, 1, 3));
        assert!(!matches_episode_row(&explicit, 1, 2));
        assert!(!matches_episode_row(&explicit, 2, 3));
    }

    #[test]
    fn decodes_gzip_and_strips_utf8_bom() {
        let plain = "\u{feff}WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n";
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(plain.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        let decoded = decode_gzip_if_needed(&compressed).unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n"
        );
        let passthrough = decode_gzip_if_needed(b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
        assert_eq!(
            String::from_utf8(passthrough).unwrap(),
            "1\n00:00:01,000 --> 00:00:02,000\nHi\n"
        );
    }

    #[test]
    fn generates_anime_title_variants() {
        let v = title_variants("Re:ZERO -Starting Life in Another World-");
        assert!(v.iter().any(|x| x.eq_ignore_ascii_case("Re Zero")));
    }
}
