//! Castle adapter — general English movies and TV via the public Castle app
//! API (`api.hlowb.com`). Responses are AES-128-CBC encrypted; the media is
//! ordinary MPEG-TS HLS using `.jpg` segment filenames. The raw stream needs no
//! custom headers, but its nonstandard segment suffix and absent CORS headers
//! make raw playback unreliable in Play's bundled ffmpeg; use the relay.

use std::time::Duration;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{
    header::{ACCEPT, ACCEPT_LANGUAGE, REFERER, USER_AGENT},
    Client, Method, Url,
};
use serde_json::{json, Value};

use crate::{
    hls::Variant,
    proxy::validate_url_syntax,
    types::{Agent, Candidate, DirectMode, MediaType, Title},
};

const BASE: &str = "https://api.hlowb.com";
const CHANNEL: &str = "IndiaA";
const CLIENT: &str = "1";
const LANG: &str = "en-US";
const SUFFIX: &str = "T!BgJB";
const PACKAGE: &str = "com.external.castle";
const SIGN_KEY: &str = "ED0955EB04E67A1D9F3305B95454FED485261475";
const API_UA: &str = "okhttp/4.9.3";

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

fn decrypt_castle(ciphertext_b64: &str, security_key_b64: &str) -> Result<String> {
    let security_material = STANDARD
        .decode(security_key_b64.trim())
        .context("invalid Castle security key encoding")?;
    let mut material = security_material;
    material.extend_from_slice(SUFFIX.as_bytes());
    if material.len() < 16 {
        material.resize(16, 0);
    }
    let key = &material[..16];
    let ciphertext = STANDARD
        .decode(ciphertext_b64.trim())
        .context("invalid Castle ciphertext encoding")?;
    let decryptor = Aes128CbcDec::new_from_slices(key, key)
        .map_err(|_| anyhow!("invalid Castle key length"))?;
    let plain = decryptor
        .decrypt_padded_vec_mut::<Pkcs7>(&ciphertext)
        .map_err(|_| anyhow!("invalid Castle ciphertext padding"))?;
    String::from_utf8(plain).context("Castle plaintext was not UTF-8")
}

/// API responses are either `{"data":"<base64 cipher>"}` or the raw cipher.
fn extract_cipher(text: &str) -> String {
    let trimmed = text.trim();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        if let Some(data) = map.get("data").and_then(Value::as_str) {
            if !data.trim().is_empty() {
                return data.trim().to_owned();
            }
        }
    }
    trimmed.to_owned()
}

fn normalize_title(value: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in value.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|v| i64::try_from(v).ok()))
        .or_else(|| value.as_str().and_then(|v| v.trim().parse::<i64>().ok()))
}

fn value_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn row_year(row: &Value) -> Option<i64> {
    ["year", "releaseYear", "videoYear"]
        .into_iter()
        .find_map(|key| row.get(key).and_then(number))
        .filter(|year| *year > 1900)
}

fn find_best_row<'a>(
    rows: &'a [Value],
    title: &str,
    year: Option<u32>,
    media_type: MediaType,
) -> Option<&'a Value> {
    let wanted_type = match media_type {
        MediaType::Series => 1,
        MediaType::Movie => 2,
    };
    let mut queries = vec![normalize_title(title)];
    if let Some(year) = year {
        queries.push(normalize_title(&format!("{title} {year}")));
    }
    queries.retain(|q| !q.is_empty());
    let mut best: Option<&Value> = None;
    let mut best_score = 0i64;
    for row in rows {
        let row_type = row.get("movieType").and_then(number).unwrap_or(0);
        if row_type != 0 && row_type != wanted_type {
            continue;
        }
        let candidate = normalize_title(
            row.get("title")
                .or_else(|| row.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if candidate.is_empty() {
            continue;
        }
        let mut score = 0i64;
        for query in &queries {
            if &candidate == query {
                score = score.max(100);
            } else if candidate.starts_with(query) || candidate.contains(query) {
                score = score.max(70);
            }
        }
        if score == 0 {
            continue;
        }
        if row_type == wanted_type {
            score += 20;
        }
        if let (Some(wanted_year), Some(candidate_year)) = (year, row_year(row)) {
            if (candidate_year - i64::from(wanted_year)).abs() <= 1 {
                score += 15;
            } else {
                score = 0;
            }
        }
        if score > best_score {
            best_score = score;
            best = Some(row);
        }
    }
    best
}

fn data_block(value: &Value) -> &Value {
    match value.get("data") {
        Some(data) if data.is_object() => data,
        _ => value,
    }
}

fn api_url(path: &str, params: &[(&str, String)]) -> Result<Url> {
    let mut url = Url::parse(&format!("{BASE}{path}"))?;
    url.query_pairs_mut()
        .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())));
    Ok(url)
}

async fn castle_json(
    client: &Client,
    method: Method,
    url: Url,
    body: Option<&Value>,
    security_key: &str,
) -> Result<Value> {
    let mut request = client
        .request(method, url)
        .header(USER_AGENT, API_UA)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header(REFERER, BASE)
        .timeout(Duration::from_secs(4));
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| anyhow!("Castle request failed"))?;
    if !response.status().is_success() {
        bail!("Castle HTTP {}", response.status().as_u16());
    }
    let text = response
        .text()
        .await
        .map_err(|_| anyhow!("Castle body failed"))?;
    let cipher = extract_cipher(&text);
    let plain = decrypt_castle(&cipher, security_key)?;
    serde_json::from_str(&plain).context("Castle payload was not JSON")
}

async fn security_key(client: &Client) -> Result<String> {
    let url = api_url(
        "/v0.1/system/getSecurityKey/1",
        &[
            ("channel", CHANNEL.into()),
            ("clientType", CLIENT.into()),
            ("lang", LANG.into()),
        ],
    )?;
    let response = client
        .get(url)
        .header(USER_AGENT, API_UA)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header(REFERER, BASE)
        .timeout(Duration::from_secs(4))
        .send()
        .await
        .map_err(|_| anyhow!("Castle security-key request failed"))?;
    if !response.status().is_success() {
        bail!("Castle security-key HTTP {}", response.status().as_u16());
    }
    let value: Value = response
        .json()
        .await
        .map_err(|_| anyhow!("Castle security-key was not JSON"))?;
    if number(&value["code"]) != Some(200) {
        bail!("Castle security-key was rejected");
    }
    value["data"]
        .as_str()
        .map(str::to_owned)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("Castle security-key response was empty"))
}

async fn details(client: &Client, security_key: &str, movie_id: &str) -> Result<Value> {
    let url = api_url(
        "/film-api/v1.9.9/movie",
        &[
            ("channel", CHANNEL.into()),
            ("clientType", CLIENT.into()),
            ("lang", LANG.into()),
            ("movieId", movie_id.into()),
            ("packageName", PACKAGE.into()),
        ],
    )?;
    castle_json(client, Method::GET, url, None, security_key).await
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Option<Candidate>> {
    let Some(name) = title.name.as_deref().filter(|n| !n.trim().is_empty()) else {
        return Ok(None);
    };
    let is_series = title.request.media_type == MediaType::Series;
    let season = title.request.season.unwrap_or(1);
    let episode = title.request.episode.unwrap_or(1);
    let security = security_key(client).await?;

    let keyword = match title.year {
        Some(year) => format!("{name} {year}"),
        None => name.to_owned(),
    };
    let search_url = api_url(
        "/film-api/v1.1.0/movie/searchByKeyword",
        &[
            ("channel", CHANNEL.into()),
            ("clientType", CLIENT.into()),
            ("keyword", keyword),
            ("lang", LANG.into()),
            ("mode", "1".into()),
            ("packageName", PACKAGE.into()),
            ("page", "1".into()),
            ("size", "30".into()),
        ],
    )?;
    let search = castle_json(client, Method::GET, search_url, None, &security).await?;
    let Some(rows) = data_block(&search).get("rows").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(row) = find_best_row(rows, name, title.year, title.request.media_type) else {
        return Ok(None);
    };
    let Some(movie_id) = ["id", "redirectId", "redirectIdStr"]
        .into_iter()
        .find_map(|key| row.get(key).and_then(value_string))
    else {
        return Ok(None);
    };

    let first_details = details(client, &security, &movie_id).await?;
    let (current_movie_id, detail_json) = if is_series {
        let series_data = data_block(&first_details);
        let Some(season_row) = series_data
            .get("seasons")
            .and_then(Value::as_array)
            .and_then(|seasons| {
                seasons
                    .iter()
                    .find(|s| number(&s["number"]) == Some(i64::from(season)))
            })
        else {
            return Ok(None);
        };
        let Some(season_id) = season_row.get("movieId").and_then(value_string) else {
            return Ok(None);
        };
        let season_details = details(client, &security, &season_id).await?;
        (season_id, season_details)
    } else {
        (movie_id, first_details)
    };
    let detail_data = data_block(&detail_json);
    let Some(episodes) = detail_data.get("episodes").and_then(Value::as_array) else {
        return Ok(None);
    };
    let episode_row = if is_series {
        episodes
            .iter()
            .find(|e| number(&e["number"]) == Some(i64::from(episode)))
    } else {
        episodes.first()
    };
    let Some(episode_row) = episode_row else {
        return Ok(None);
    };
    let Some(episode_id) = episode_row.get("id").and_then(value_string) else {
        return Ok(None);
    };

    let body = json!({
        "mode": "1",
        "appMarket": "GuanWang",
        "clientType": CLIENT,
        "woolUser": "false",
        "apkSignKey": SIGN_KEY,
        "androidVersion": "13",
        "movieId": current_movie_id,
        "episodeId": episode_id,
        "isNewUser": "true",
        "resolution": "2",
        "packageName": PACKAGE
    });
    let video_url = api_url(
        "/film-api/v2.0.1/movie/getVideo2",
        &[
            ("clientType", CLIENT.into()),
            ("packageName", PACKAGE.into()),
            ("channel", CHANNEL.into()),
            ("lang", LANG.into()),
        ],
    )?;
    let video = castle_json(client, Method::POST, video_url, Some(&body), &security).await?;
    let Some(playlist) = data_block(&video)
        .get("videoUrl")
        .and_then(Value::as_str)
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
    else {
        return Ok(None);
    };
    validate_url_syntax(playlist)?;

    // The API labels its shared resolution-2 rendition "HD 720P", but the
    // playlist it returns actually decodes at 960×540. Rank and label it from
    // the observed resolution rather than the optimistic API label.
    let quality_hint = Some(Variant {
        width: 960,
        height: 540,
        bandwidth: 0,
        codecs: None,
        video_range: None,
    });
    Ok(Some(Candidate {
        provider: "Castle",
        url: playlist.to_owned(),
        agent: Agent::Chrome,
        referer: None,
        // The segments are MPEG-TS behind .jpg URLs. FFmpeg rejects that
        // extension without our playlist rewrite/MIME normalization, and the
        // CDN sends no CORS headers, so this is a relayed source.
        direct: DirectMode::ProxyOnly,
        quality_hint,
    }))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(Some(candidate)) => vec![candidate],
        Ok(None) => Vec::new(),
        Err(err) => {
            tracing::debug!(target: "play_engine::castle", reason = %err, "Castle unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    #[test]
    fn encrypted_payload_round_trips_with_castle_key_derivation() {
        let security = STANDARD.encode(b"fJATm*kgfJ");
        let mut material = b"fJATm*kgfJ".to_vec();
        material.extend_from_slice(SUFFIX.as_bytes());
        assert_eq!(material.len(), 16);
        type Enc = cbc::Encryptor<aes::Aes128>;
        let ciphertext = Enc::new_from_slices(&material, &material)
            .unwrap()
            .encrypt_padded_vec_mut::<Pkcs7>(br#"{"code":200,"data":{"rows":[]}}"#);
        let encoded = STANDARD.encode(ciphertext);
        let plain = decrypt_castle(&encoded, &security).unwrap();
        assert_eq!(plain, r#"{"code":200,"data":{"rows":[]}}"#);
        assert!(decrypt_castle("not-valid-base64", &security).is_err());
    }

    #[test]
    fn envelope_extraction_accepts_wrapped_and_raw_cipher() {
        assert_eq!(extract_cipher(r#"{"data":"YWJjZA=="}"#), "YWJjZA==");
        assert_eq!(extract_cipher("  YWJjZA==\n"), "YWJjZA==");
        assert_eq!(extract_cipher(r#"{"data":{}}"#), r#"{"data":{}}"#);
    }

    #[test]
    fn title_matching_prefers_exact_title_and_expected_type() {
        let rows = vec![
            json!({"id": 1, "title": "Dial 1975", "movieType": 2}),
            json!({"id": 2, "title": "Jaws", "movieType": 2}),
            json!({"id": 3, "title": "Jaws", "movieType": 1}),
            json!({"id": 4, "title": "Jaws 2", "movieType": 2, "year": 1978}),
        ];
        let best = find_best_row(&rows, "Jaws", Some(1975), MediaType::Movie).unwrap();
        assert_eq!(best["id"], 2);
        let best_show = find_best_row(&rows, "Jaws", Some(1975), MediaType::Series).unwrap();
        assert_eq!(best_show["id"], 3);
        assert!(find_best_row(&rows, "No Such Film", None, MediaType::Movie).is_none());
        assert_eq!(
            normalize_title("  Spider-Man: No Way Home! "),
            "spider man no way home"
        );
    }
}
