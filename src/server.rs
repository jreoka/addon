use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use anyhow::Result;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{
        header::{
            ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
            HOST,
        },
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::{
    config::Config,
    proxy::{direct_request_headers, fetch_follow, now_secs, proxy_handler, read_limited, TokenCodec},
    resolver::{Resolver, StreamChoice},
    subtitles::{decode_gzip_if_needed, SubtitleAggregator},
    types::{Agent, DirectMode, RequestKey},
};

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_CSS: &str = include_str!("../static/app.css");
const APP_JS: &str = include_str!("../static/app.js");
const FAVICON_SVG: &str = include_str!("../static/favicon.svg");
const CSP_HEADER: &str =
    "default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'";
const MAX_SUBTITLE_WIRE_BYTES: usize = 12 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub resolver: Resolver,
    pub codec: TokenCodec,
    pub playback_slots: Arc<Semaphore>,
    pub subtitles: SubtitleAggregator,
}

impl AppState {
    pub fn new(config: Config) -> Result<Self> {
        let config = Arc::new(config);
        let resolver = Resolver::new(config.clone())?;
        let codec = TokenCodec::new(&config.token_secret, config.playback_ttl_secs);
        let playback_slots = Arc::new(Semaphore::new(config.max_playback_connections));
        let subtitles = SubtitleAggregator::new(resolver.http().clone());
        Ok(Self {
            config,
            resolver,
            codec,
            playback_slots,
            subtitles,
        })
    }

    pub fn public_base(&self, headers: &HeaderMap) -> String {
        if let Some(base) = &self.config.public_url {
            return base.clone();
        }
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|p| *p == "http" || *p == "https")
            .unwrap_or("http");
        let fallback = format!("127.0.0.1:{}", self.config.bind.port());
        let host = headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|h| valid_host(h))
            .unwrap_or(&fallback);
        format!("{proto}://{host}")
    }
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

fn add_cors(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range, Content-Type"),
    );
}

fn json_response(status: StatusCode, body: Value, cache_control: &'static str) -> Response {
    let mut response = Json(body).into_response();
    *response.status_mut() = status;
    add_cors(&mut response);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    response
}

fn static_response(body: &'static str, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP_HEADER));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
    response
}

fn subtitle_content_type(format: &str) -> &'static str {
    match format {
        "vtt" => "text/vtt; charset=utf-8",
        "srt" => "application/x-subrip",
        _ => "text/plain; charset=utf-8",
    }
}

pub fn manifest() -> Value {
    json!({
        "id": "moe.dill.addon",
        "version": "1.0.0",
        "name": "Play",
        "description": "Direct stream resolution addon powered by Play.",
        "resources": ["stream", "subtitles"],
        "types": ["movie", "series"],
        "idPrefixes": ["tt"],
        "catalogs": []
    })
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/app.css", get(css_handler))
        .route("/app.js", get(js_handler))
        .route("/favicon.svg", get(favicon_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route(
            "/manifest.json",
            get(manifest_handler).options(options_response),
        )
        .route(
            "/stream/{kind}/{*rest}",
            get(stream_handler).options(options_response),
        )
        .route(
            "/subtitles/{kind}/{*rest}",
            get(subtitles_handler).options(options_response),
        )
        .route(
            "/subtitles/file/{token}",
            get(subtitle_file_handler).options(options_response),
        )
        .route(
            "/p/{token}/{*rest}",
            get(proxy_handler).options(options_response),
        )
        .route("/health", get(health_handler).options(options_response))
        .fallback(fallback)
        .with_state(state)
}

pub fn stream_entry(
    choice: &StreamChoice,
    binge_group: &str,
    playback_url: String,
    direct: bool,
) -> Value {
    let mut behavior = serde_json::Map::new();
    behavior.insert("bingeGroup".to_owned(), Value::String(binge_group.to_owned()));
    if direct {
        match choice.direct_mode {
            DirectMode::NativeHeaders => {
                let request: serde_json::Map<String, Value> =
                    direct_request_headers(choice.agent, choice.referer.as_deref())
                        .into_iter()
                        .map(|(name, value)| (name, Value::String(value)))
                        .collect();
                behavior.insert("notWebReady".to_owned(), Value::Bool(true));
                behavior.insert("proxyHeaders".to_owned(), json!({ "request": request }));
            }
            DirectMode::NativeNoHeaders => {
                behavior.insert("notWebReady".to_owned(), Value::Bool(true));
            }
            DirectMode::Universal | DirectMode::ProxyOnly => {}
        }
    }
    json!({
        "name": "Play",
        "title": "Play",
        "url": if direct { choice.url.as_str() } else { playback_url.as_str() },
        "behaviorHints": Value::Object(behavior),
    })
}

async fn index_handler() -> Response {
    static_response(INDEX_HTML, "text/html; charset=utf-8")
}

async fn css_handler() -> Response {
    static_response(APP_CSS, "text/css; charset=utf-8")
}

async fn js_handler() -> Response {
    static_response(APP_JS, "application/javascript; charset=utf-8")
}

async fn favicon_handler() -> Response {
    static_response(FAVICON_SVG, "image/svg+xml")
}

async fn manifest_handler() -> Response {
    json_response(StatusCode::OK, manifest(), "public, max-age=3600")
}

async fn stream_handler(
    State(state): State<AppState>,
    Path((kind, rest)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(key) = RequestKey::parse(&kind, &rest) else {
        return json_response(StatusCode::OK, json!({ "streams": [] }), "no-store");
    };
    let mut streams = Vec::new();
    if let Some(choice) = state.resolver.resolve(&key).await {
        let binge_group = format!("play-{}", key.base_id);
        let direct = choice.is_direct(state.config.playback_mode);
        let entry = if direct {
            Some(stream_entry(&choice, &binge_group, String::new(), true))
        } else {
            state
                .codec
                .issue(
                    &choice.url,
                    choice.agent,
                    choice.referer.as_deref(),
                    now_secs(),
                )
                .ok()
                .map(|token| {
                    let playback_url = format!("{}/p/{token}/play.m3u8", state.public_base(&headers));
                    stream_entry(&choice, &binge_group, playback_url, false)
                })
        };
        if let Some(entry) = entry {
            streams.push(entry);
        }
    }
    let cache = if streams.is_empty() {
        "no-store"
    } else {
        "public, max-age=120, stale-while-revalidate=60"
    };
    json_response(StatusCode::OK, json!({ "streams": streams }), cache)
}

async fn subtitles_handler(
    State(state): State<AppState>,
    Path((kind, rest)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(key) = RequestKey::parse(&kind, &rest) else {
        return json_response(StatusCode::OK, json!({ "subtitles": [] }), "no-store");
    };
    let title_hint = state
        .resolver
        .title_for(&key)
        .await
        .ok()
        .and_then(|title| title.name);
    let tracks = state
        .subtitles
        .aggregate(&key, title_hint.as_deref())
        .await;
    let base = state.public_base(&headers);
    let mut subtitles = Vec::new();
    for track in tracks {
        let url = if track.source == "opensubtitles-rest" {
            match state.codec.issue(
                &track.url,
                Agent::Chrome,
                Some("https://www.opensubtitles.org/"),
                now_secs(),
            ) {
                Ok(token) => format!("{base}/subtitles/file/{token}"),
                Err(_) => continue,
            }
        } else {
            track.url
        };
        subtitles.push(json!({
            "id": track.id,
            "url": url,
            "lang": track.language,
        }));
    }
    let cache = if subtitles.is_empty() {
        "no-store"
    } else {
        "public, max-age=1800"
    };
    json_response(StatusCode::OK, json!({ "subtitles": subtitles }), cache)
}

async fn subtitle_file_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Response {
    let Ok(claims) = state.codec.verify(&token, now_secs()) else {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "invalid_or_expired_subtitle_capability" }),
            "no-store",
        );
    };
    let fetched = async {
        let (_, response) = fetch_follow(
            state.resolver.http(),
            Method::GET,
            &claims.url,
            claims.agent,
            claims.referer.as_deref(),
            None,
            std::time::Duration::from_secs(12),
        )
        .await?;
        if !response.status().is_success() {
            anyhow::bail!("subtitle upstream returned {}", response.status());
        }
        read_limited(
            response,
            MAX_SUBTITLE_WIRE_BYTES,
            std::time::Duration::from_secs(15),
        )
        .await
    }
    .await;
    let Ok(raw) = fetched else {
        return json_response(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "subtitle_unavailable" }),
            "no-store",
        );
    };
    let Ok(body) = decode_gzip_if_needed(&raw) else {
        return json_response(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "subtitle_decode_failed" }),
            "no-store",
        );
    };
    let path_lower = claims.url.to_lowercase();
    let format = if path_lower.contains(".vtt") {
        "vtt"
    } else if path_lower.contains(".srt") {
        "srt"
    } else {
        "plain"
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    add_cors(&mut response);
    let headers = response.headers_mut();
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(subtitle_content_type(format)),
    );
    response
}

async fn health_handler() -> Response {
    json_response(StatusCode::OK, json!({ "ok": true }), "no-store")
}

async fn fallback(method: Method) -> Response {
    if method == Method::OPTIONS {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        add_cors(&mut response);
        response
    } else {
        json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "not_found" }),
            "no-store",
        )
    }
}

async fn options_response() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    add_cors(&mut response);
    response
}

#[cfg(test)]
pub(crate) fn test_config() -> Config {
    Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        public_url: Some("https://addon.dill.moe".to_owned()),
        token_secret: b"a fixed test-only secret of sufficient length".to_vec(),
        cache_ttl: Duration::from_secs(60),
        negative_ttl: Duration::from_secs(10),
        playback_ttl_secs: 600,
        max_lookup_concurrency: 2,
        max_playback_connections: 16,
        playback_mode: crate::config::PlaybackMode::Proxy,
        tmdb_api_key: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::Variant;

    #[test]
    fn manifest_includes_stream_and_subtitles_with_no_catalogs() {
        let m = manifest();
        assert_eq!(m["id"], "moe.dill.addon");
        assert_eq!(m["version"], "1.0.0");
        assert_eq!(m["resources"], json!(["stream", "subtitles"]));
        assert_eq!(m["types"], json!(["movie", "series"]));
        assert_eq!(m["idPrefixes"], json!(["tt"]));
        assert_eq!(m["catalogs"], json!([]));
    }

    #[test]
    fn request_key_parses_movie_and_series_ids() {
        let movie = RequestKey::parse("movie", "tt0133093.json").unwrap();
        assert_eq!(movie.base_id, "tt0133093");
        assert_eq!(movie.season, None);
        assert_eq!(movie.episode, None);

        let ep = RequestKey::parse("series", "tt0903747:1:1.json").unwrap();
        assert_eq!(ep.base_id, "tt0903747");
        assert_eq!(ep.season, Some(1));
        assert_eq!(ep.episode, Some(1));

        assert!(RequestKey::parse("movie", "invalid").is_none());
        assert!(RequestKey::parse("series", "tt0903747").is_none());
    }

    #[test]
    fn stream_entry_maps_proxy_and_direct_headers() {
        let mut choice = StreamChoice {
            url: "https://cdn.example/master.m3u8".into(),
            provider: "Movy",
            agent: Agent::Movy,
            referer: Some("https://www.movy.sx/".into()),
            variant: Variant {
                width: 3840,
                height: 2160,
                bandwidth: 16_000_000,
                codecs: Some("avc1.640033,mp4a.40.2".into()),
                video_range: None,
            },
            direct_mode: DirectMode::NativeHeaders,
            provider_priority: 0,
        };

        let proxied = stream_entry(
            &choice,
            "play-tt0133093",
            "https://addon.dill.moe/p/token/play.m3u8".into(),
            false,
        );
        assert_eq!(proxied["name"], "Play");
        assert_eq!(proxied["title"], "Play");
        assert_eq!(proxied["url"], "https://addon.dill.moe/p/token/play.m3u8");
        assert_eq!(proxied["behaviorHints"]["bingeGroup"], "play-tt0133093");
        assert!(proxied["behaviorHints"].get("proxyHeaders").is_none());

        let direct = stream_entry(&choice, "play-tt0133093", String::new(), true);
        assert_eq!(direct["name"], "Play");
        assert_eq!(direct["title"], "Play");
        assert_eq!(direct["url"], "https://cdn.example/master.m3u8");
        assert_eq!(direct["behaviorHints"]["notWebReady"], true);
        assert_eq!(direct["behaviorHints"]["bingeGroup"], "play-tt0133093");
        assert_eq!(
            direct["behaviorHints"]["proxyHeaders"]["request"]["Referer"],
            "https://www.movy.sx/"
        );

        choice.direct_mode = DirectMode::Universal;
        let universal = stream_entry(&choice, "play-tt0133093", String::new(), true);
        assert!(universal["behaviorHints"].get("notWebReady").is_none());
    }

    #[test]
    fn public_url_prefers_explicit_origin_and_rejects_bad_hosts() {
        let state = AppState::new(test_config()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("attacker.example"));
        assert_eq!(state.public_base(&headers), "https://addon.dill.moe");

        let mut cfg = test_config();
        cfg.public_url = None;
        cfg.bind = "127.0.0.1:7070".parse().unwrap();
        let state = AppState::new(cfg).unwrap();
        headers.insert(HOST, HeaderValue::from_static("addon.dill.moe"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(state.public_base(&headers), "https://addon.dill.moe");
        headers.insert(HOST, HeaderValue::from_static("bad host/<script>"));
        assert_eq!(state.public_base(&headers), "https://127.0.0.1:7070");
    }

    #[test]
    fn subtitle_token_round_trips_and_content_types_match() {
        let state = AppState::new(test_config()).unwrap();
        let now = now_secs();
        let token = state
            .codec
            .issue(
                "https://dl.opensubtitles.org/en/download/src-api/vrf-abc/file/123.gz",
                Agent::Chrome,
                Some("https://www.opensubtitles.org/"),
                now,
            )
            .unwrap();
        let claims = state.codec.verify(&token, now).unwrap();
        assert_eq!(
            claims.url,
            "https://dl.opensubtitles.org/en/download/src-api/vrf-abc/file/123.gz"
        );
        assert_eq!(subtitle_content_type("vtt"), "text/vtt; charset=utf-8");
        assert_eq!(subtitle_content_type("srt"), "application/x-subrip");
        assert_eq!(subtitle_content_type("ass"), "text/plain; charset=utf-8");
    }

    #[tokio::test]
    async fn routes_serve_manifest_health_cors_subtitles_and_index_csp() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = AppState::new(test_config()).unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app(state)).await;
        });

        let client = reqwest::Client::new();
        let manifest_resp = client
            .get(format!("http://{addr}/manifest.json"))
            .send()
            .await
            .unwrap();
        assert_eq!(manifest_resp.status(), StatusCode::OK);
        assert_eq!(
            manifest_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        let manifest_json: Value = manifest_resp.json().await.unwrap();
        assert_eq!(manifest_json["id"], "moe.dill.addon");
        assert_eq!(manifest_json["resources"], json!(["stream", "subtitles"]));
        assert_eq!(manifest_json["catalogs"], json!([]));

        let health_resp = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        assert_eq!(
            health_resp.json::<Value>().await.unwrap(),
            json!({ "ok": true })
        );

        for path in [
            "/stream/series/tt0903747%3A1%3A1.json",
            "/subtitles/series/tt7136968%3A1%3A1.json",
        ] {
            let options_resp = client
                .request(Method::OPTIONS, format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(options_resp.status(), StatusCode::NO_CONTENT);
            assert_eq!(
                options_resp
                    .headers()
                    .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                    .unwrap(),
                "*"
            );
        }

        let invalid_subs = client
            .get(format!("http://{addr}/subtitles/movie/invalid"))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_subs.status(), StatusCode::OK);
        assert_eq!(
            invalid_subs.json::<Value>().await.unwrap(),
            json!({ "subtitles": [] })
        );

        let bad_token = client
            .get(format!("http://{addr}/subtitles/file/not-a-valid-token"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_token.status(), StatusCode::FORBIDDEN);

        let index_resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(index_resp.status(), StatusCode::OK);
        assert!(index_resp.headers().get(CONTENT_SECURITY_POLICY).is_some());
        let html = index_resp.text().await.unwrap();
        assert!(!html.contains("onclick="));
        assert!(!html.contains("View manifest"));
        assert!(html.contains("id=\"copy-btn\""));
        assert!(html.contains("href=\"/favicon.svg\""));

        for path in ["/favicon.svg", "/favicon.ico"] {
            let fav = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(fav.status(), StatusCode::OK);
            assert_eq!(fav.headers().get(CONTENT_TYPE).unwrap(), "image/svg+xml");
            assert!(fav.text().await.unwrap().contains("#0b5ce0"));
        }

        server.abort();
    }
}
