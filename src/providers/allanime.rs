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

const API_URL: &str = "https://api.allanime.day/api";
const REFERER_URL: &str = "https://allanime.to/";

fn normalize_title(raw: &str) -> String {
    raw.to_lowercase()
        .replace([':', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_show_id(json: &Value, expected_name: &str) -> Option<String> {
    let edges = json.pointer("/data/shows/edges")?.as_array()?;
    let target = normalize_title(expected_name);
    for edge in edges {
        let id = edge.get("_id").and_then(Value::as_str)?;
        let name = edge.get("name").and_then(Value::as_str).unwrap_or("");
        let eng = edge.get("englishName").and_then(Value::as_str).unwrap_or("");
        let n1 = normalize_title(name);
        let n2 = normalize_title(eng);
        if n1 == target || n2 == target || n1.contains(&target) || n2.contains(&target) {
            return Some(id.to_owned());
        }
    }
    edges.first()?.get("_id").and_then(Value::as_str).map(str::to_owned)
}

fn extract_hls_sources(json: &Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let Some(sources) = json.pointer("/data/episode/sourceUrls").and_then(Value::as_array) else {
        return out;
    };
    for item in sources {
        if out.len() >= 2 {
            break;
        }
        let Some(raw) = item.get("sourceUrl").and_then(Value::as_str) else {
            continue;
        };
        if !raw.starts_with("https://") || !raw.contains(".m3u8") {
            continue;
        }
        if validate_url_syntax(raw).is_ok() && !out.iter().any(|c: &Candidate| c.url == raw) {
            out.push(Candidate {
                provider: "AllAnime",
                url: raw.to_owned(),
                agent: Agent::AllAnime,
                referer: Some(REFERER_URL.to_owned()),
                direct: DirectMode::ProxyOnly,
                quality_hint: None,
            });
        }
    }
    out
}

async fn graphql_get(client: &Client, query: &str, variables: Value) -> Result<Value> {
    let mut url = Url::parse(API_URL)?;
    url.query_pairs_mut()
        .append_pair("variables", &variables.to_string())
        .append_pair("query", query);
    validate_public_url(&url).await?;
    let res = with_upstream_headers(client.get(url), Agent::AllAnime, Some(REFERER_URL))
        .header(ACCEPT, "application/json")
        .header(ORIGIN, "https://allanime.to")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("AllAnime request failed")?;
    if !res.status().is_success() {
        bail!("AllAnime HTTP {}", res.status().as_u16());
    }
    let bytes = read_limited(res, 256 * 1024, Duration::from_secs(5)).await?;
    serde_json::from_slice(&bytes).context("AllAnime response was not JSON")
}

async fn discover_inner(client: &Client, title: &Title) -> Result<Vec<Candidate>> {
    if title.request.media_type != MediaType::Series {
        return Ok(Vec::new());
    }
    let Some(name) = title.name.as_deref() else {
        return Ok(Vec::new());
    };
    let search_query = "query($search:SearchInput){shows(search:$search,limit:5,page:1,translationType:sub){edges{_id name englishName}}}";
    let search_vars = serde_json::json!({ "search": { "query": name } });
    let search_json = graphql_get(client, search_query, search_vars).await?;
    let Some(show_id) = parse_show_id(&search_json, name) else {
        return Ok(Vec::new());
    };
    let ep_num = title.request.episode.unwrap_or(1).to_string();
    let ep_query = "query($showId:String!,$translationType:VaildTranslationTypeEnumType!,$episodeString:String!){episode(showId:$showId,translationType:$translationType,episodeString:$episodeString){sourceUrls}}";
    let ep_vars = serde_json::json!({ "showId": show_id, "translationType": "sub", "episodeString": ep_num });
    let ep_json = graphql_get(client, ep_query, ep_vars).await?;
    Ok(extract_hls_sources(&ep_json))
}

pub async fn discover(client: &Client, title: &Title) -> Vec<Candidate> {
    match discover_inner(client, title).await {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!(target: "play_engine::allanime", reason = %err, "AllAnime unavailable");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_anime_titles_and_matches_show() {
        let json: Value = serde_json::from_str(
            r#"{"data":{"shows":{"edges":[{"_id":"abc123","name":"Re:Zero kara Hajimeru","englishName":"Re:ZERO -Starting Life in Another World-"}]}}}"#
        ).unwrap();
        assert_eq!(parse_show_id(&json, "Re:ZERO: Starting Life in Another World").as_deref(), Some("abc123"));
    }
}
