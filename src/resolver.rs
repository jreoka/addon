use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::future::join_all;
use moka::future::Cache;
use reqwest::{
    header::{ACCEPT, USER_AGENT},
    Client, Method, Url,
};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::{
    config::{Config, PlaybackMode},
    hls::{inspect_playlist, Variant},
    providers::{allanime, autoembed, castle, cinejoy, miruro, movy, rivestream, vidfast, vidsrc, vidzee, vixsrc},
    proxy::{fetch_follow, outbound_client, read_limited, CHROME_UA},
    types::{Agent, Candidate, DirectMode, MediaType, RequestKey, Title},
};

const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StreamChoice {
    pub url: String,
    pub provider: &'static str,
    pub agent: Agent,
    pub referer: Option<String>,
    pub variant: Variant,
    pub direct_mode: DirectMode,
    pub(crate) provider_priority: u8,
}

impl StreamChoice {
    fn new(candidate: &Candidate, variant: Variant) -> Self {
        let provider_priority = match candidate.provider {
            "Movy" => 6,
            "VidSrc" => 5,
            "Castle" => 4,
            "Cinejoy" => 3,
            "Miruro Sun" => 4,
            "Miruro Bee" => 3,
            "VidFast" => 5,
            "AutoEmbed" => 4,
            "RiveStream" => 4,
            "AllAnime" => 3,
            "Miruro Hop" => 2,
            "VidZee" => 2,
            "VixSrc" => 1,
            _ => 0,
        };
        Self {
            url: candidate.url.clone(),
            provider: candidate.provider,
            agent: candidate.agent,
            referer: candidate.referer.clone(),
            variant,
            direct_mode: candidate.direct,
            provider_priority,
        }
    }

    /// Providers whose child playlists open reliably come first; Cinejoy is a
    /// last-resort candidate because its master can validate while the signed
    /// audio/video child playlists return upstream 404s. Within each tier:
    /// highest resolution, then declared total bitrate (a better proxy for
    /// audio fidelity when two 4K masters package different audio encodes),
    /// then actual pixels, codec preference and provider.
    fn score(&self) -> (u8, u32, u64, u64, u8, u8) {
        let (nominal, pixels, bandwidth, codec) = self.variant.ranking_tuple();
        let reliable = u8::from(self.provider != "Cinejoy");
        (
            reliable,
            nominal,
            bandwidth,
            pixels,
            codec,
            self.provider_priority,
        )
    }

    pub fn title_label(&self) -> String {
        self.variant.display_title()
    }

    /// Whether the response for this choice will be a raw upstream URL rather
    /// than the engine's signed relay URL.
    pub fn is_direct(&self, mode: PlaybackMode) -> bool {
        match mode {
            PlaybackMode::Auto => self.direct_mode == DirectMode::Universal,
            PlaybackMode::Direct => self.direct_mode != DirectMode::ProxyOnly,
            PlaybackMode::Proxy => false,
        }
    }
}

#[derive(Clone)]
struct CachedChoice {
    choice: Vec<StreamChoice>,
    valid_until: Instant,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ProviderHealthSnapshot {
    pub id: String,
    pub name: String,
    pub categories: Vec<&'static str>,
    pub successes: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub avg_latency_ms: u64,
    pub cooldown_remaining_secs: u64,
}

#[derive(Clone, Default)]
struct ProviderStat {
    successes: u64,
    failures: u64,
    consecutive_failures: u32,
    total_latency_ms: u64,
    cooldown_until: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct ProviderHealthRegistry {
    stats: Arc<std::sync::RwLock<std::collections::HashMap<&'static str, ProviderStat>>>,
}

impl ProviderHealthRegistry {
    pub fn is_available(&self, id: &str) -> bool {
        let map = self
            .stats
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match map.get(id).and_then(|s| s.cooldown_until) {
            Some(until) => Instant::now() >= until,
            None => true,
        }
    }

    pub fn record(&self, id: &'static str, ok: bool, latency_ms: u64) {
        let mut map = self
            .stats
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(id).or_default();
        if ok {
            entry.successes = entry.successes.saturating_add(1);
            entry.consecutive_failures = 0;
            entry.total_latency_ms = entry.total_latency_ms.saturating_add(latency_ms);
            entry.cooldown_until = None;
        } else {
            entry.failures = entry.failures.saturating_add(1);
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            if entry.consecutive_failures >= 3 {
                let backoff = (15u64 * (1u64 << (entry.consecutive_failures.saturating_sub(3).min(4)))).min(240);
                entry.cooldown_until = Some(Instant::now() + Duration::from_secs(backoff));
            }
        }
    }

    pub fn reset(&self) {
        self.stats
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub fn snapshots(&self) -> Vec<ProviderHealthSnapshot> {
        let catalog: &[(&str, &str, &[&str])] = &[
            ("movy", "Movy", &["movie", "series"]),
            ("vidsrc", "VidSrc", &["movie", "series"]),
            ("vidfast", "VidFast", &["movie", "series"]),
            ("autoembed", "AutoEmbed", &["movie", "series"]),
            ("rivestream", "RiveStream", &["movie", "series", "anime"]),
            ("castle", "Castle", &["movie", "series"]),
            ("vixsrc", "VixSrc", &["movie", "series"]),
            ("vidzee", "VidZee", &["movie", "series"]),
            ("cinejoy", "Cinejoy", &["movie", "series"]),
            ("miruro", "Miruro", &["anime"]),
            ("allanime", "AllAnime", &["anime"]),
        ];
        let map = self
            .stats
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        catalog
            .iter()
            .map(|(id, name, cats)| {
                let st = map.get(id).cloned().unwrap_or_default();
                let avg = st.total_latency_ms.checked_div(st.successes).unwrap_or(0);
                let cooldown = st.cooldown_until.filter(|u| *u > now).map(|u| u.duration_since(now).as_secs()).unwrap_or(0);
                ProviderHealthSnapshot {
                    id: (*id).to_owned(),
                    name: (*name).to_owned(),
                    categories: cats.to_vec(),
                    successes: st.successes,
                    failures: st.failures,
                    consecutive_failures: st.consecutive_failures,
                    avg_latency_ms: avg,
                    cooldown_remaining_secs: cooldown,
                }
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct Resolver {
    http: Client,
    config: Arc<Config>,
    results: Cache<String, CachedChoice>,
    metadata: Cache<String, Arc<Title>>,
    lookup_slots: Arc<Semaphore>,
    /// One async mutex per in-flight result key. Weak references let idle keys
    /// disappear automatically, so coalescing never grows an unbounded map.
    lookup_locks: Arc<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
    pub health: ProviderHealthRegistry,
}

impl Resolver {
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let http = outbound_client()?;
        // Moka evicts backgrounds after this TTL. Individual entries also carry
        // their own `valid_until`, including the shorter negative-cache lifetime.
        let results_ttl = config.cache_ttl + Duration::from_secs(60);
        let results = Cache::builder()
            .max_capacity(512)
            .time_to_live(results_ttl)
            .build();
        let metadata = Cache::builder()
            .max_capacity(512)
            .time_to_live(Duration::from_secs(24 * 3600))
            .build();
        let lookup_slots = Arc::new(Semaphore::new(config.max_lookup_concurrency));
        Ok(Self {
            http,
            config,
            results,
            metadata,
            lookup_slots,
            lookup_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            health: ProviderHealthRegistry::default(),
        })
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub async fn clear_cache(&self) {
        self.results.invalidate_all();
        self.metadata.invalidate_all();
    }

    pub async fn resolve_filtered(
        &self,
        key: &RequestKey,
        allowed: Option<&[String]>,
        budget_secs: Option<u64>,
    ) -> Vec<StreamChoice> {
        self.resolve_cached(key, allowed, budget_secs).await
    }

    /// Resolve exactly one best candidate (or none). Successful answers are
    /// cached briefly; empty answers are negatively cached for less time.
    pub async fn resolve(&self, key: &RequestKey) -> Option<StreamChoice> {
        self.resolve_cached(key, None, None).await.into_iter().next()
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self
            .lookup_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(lock) = map.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        if map.len() >= 256 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Every resolution path, including multi-stream requests from both real
    /// clients, shares one bounded, coalescing, mode/filter-aware cache.
    fn result_cache_key(
        key: &RequestKey,
        allowed: Option<&[String]>,
        mode: PlaybackMode,
    ) -> String {
        let mode = match mode {
            PlaybackMode::Auto => "auto",
            PlaybackMode::Direct => "direct",
            PlaybackMode::Proxy => "proxy",
        };
        match allowed {
            None => format!("{}:{mode}:all", key.cache_key()),
            Some(list) => {
                let mut providers: Vec<String> = list
                    .iter()
                    .map(|p| p.trim().to_ascii_lowercase())
                    .filter(|p| !p.is_empty())
                    .collect();
                providers.sort();
                providers.dedup();
                format!("{}:{mode}:only={}", key.cache_key(), providers.join(","))
            }
        }
    }

    async fn resolve_cached(
        &self,
        key: &RequestKey,
        allowed: Option<&[String]>,
        budget_secs: Option<u64>,
    ) -> Vec<StreamChoice> {
        let cache_key = Self::result_cache_key(key, allowed, self.config.playback_mode);
        if let Some(cached) = self.results.get(&cache_key).await {
            if cached.valid_until > Instant::now() {
                return cached.choice;
            }
        }

        // Coalesce concurrent identical lookups. Without this, opening a title
        // on desktop and Android at once, or retrying during a cold start,
        // multiplies provider work and can exhaust the lookup budget.
        let key_lock = self.key_lock(&cache_key);
        let _singleflight = key_lock.lock().await;
        if let Some(cached) = self.results.get(&cache_key).await {
            if cached.valid_until > Instant::now() {
                return cached.choice;
            }
        }

        let permit = match tokio::time::timeout(
            Duration::from_secs(26),
            self.lookup_slots.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            _ => {
                tracing::warn!(target: "play_engine::resolver", "all lookup slots are busy");
                return Vec::new();
            }
        };

        let title = match self.title_for(key).await {
            Ok(title) => title,
            Err(err) => {
                tracing::debug!(target: "play_engine::resolver", reason = %err, "title metadata unavailable");
                drop(permit);
                return Vec::new();
            }
        };
        let choices = discover_ranked(
            &self.http,
            &title,
            self.config.playback_mode,
            &self.health,
            allowed,
            budget_secs,
        )
        .await;
        let ttl = if choices.is_empty() {
            self.config.negative_ttl
        } else {
            self.config.cache_ttl
        };
        self.results
            .insert(
                cache_key,
                CachedChoice {
                    choice: choices.clone(),
                    valid_until: Instant::now() + ttl,
                },
            )
            .await;
        drop(permit);
        choices
    }

    async fn title_for(&self, key: &RequestKey) -> Result<Title> {
        let meta_key = format!("{:?}:{}", key.media_type, key.base_id);
        if let Some(base) = self.metadata.get(&meta_key).await {
            let mut title = (*base).clone();
            title.request = key.clone();
            return Ok(title);
        }
        let title = resolve_title(&self.http, key, self.config.tmdb_api_key.as_deref()).await?;
        self.metadata
            .insert(meta_key, Arc::new(title.clone()))
            .await;
        Ok(title)
    }
}

fn parse_year(value: &str) -> Option<u32> {
    let first = value.trim().get(..4)?;
    first
        .parse::<u32>()
        .ok()
        .filter(|y| (1850..=2200).contains(y))
}

fn value_year(value: &Value) -> Option<u32> {
    match value {
        Value::String(s) => parse_year(s),
        Value::Number(n) => n.as_u64().and_then(|y| u32::try_from(y).ok()),
        _ => None,
    }
}

fn tmdb_id_from_value(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
}

fn tmdb_type_path(media_type: MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "movie",
        MediaType::Series => "tv",
    }
}

async fn get_metadata_json(client: &Client, url: Url) -> Result<Value> {
    let response = client
        .get(url)
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "application/json")
        .timeout(Duration::from_secs(4))
        .send()
        .await
        .map_err(|_| anyhow!("metadata request failed"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("metadata HTTP {}", status.as_u16());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| anyhow!("metadata body failed"))?;
    if bytes.len() > 2 * 1024 * 1024 {
        bail!("metadata response too large");
    }
    serde_json::from_slice(&bytes).context("metadata response was not JSON")
}

#[derive(Debug, Default)]
struct TmdbDetails {
    name: Option<String>,
    year: Option<u32>,
    imdb_id: Option<String>,
    total_seasons: Option<u32>,
}

async fn tmdb_details(
    client: &Client,
    media_type: MediaType,
    tmdb_id: u32,
    api_key: Option<&str>,
) -> Result<TmdbDetails> {
    let host = if api_key.is_some() {
        "https://api.themoviedb.org"
    } else {
        "https://db.wecollege.net"
    };
    let mut url = Url::parse(&format!(
        "{host}/3/{}/{}",
        tmdb_type_path(media_type),
        tmdb_id
    ))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("append_to_response", "external_ids");
        if let Some(key) = api_key {
            query.append_pair("api_key", key);
        }
    }
    let json = get_metadata_json(client, url).await?;
    let name = json
        .get(if media_type == MediaType::Movie {
            "title"
        } else {
            "name"
        })
        .and_then(Value::as_str)
        .map(str::to_owned);
    let date = json
        .get(if media_type == MediaType::Movie {
            "release_date"
        } else {
            "first_air_date"
        })
        .and_then(Value::as_str)
        .unwrap_or("");
    let year = parse_year(date);
    let imdb_id = json
        .get("external_ids")
        .and_then(|v| v.get("imdb_id"))
        .or_else(|| json.get("imdb_id"))
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("tt") && id.len() <= 20)
        .map(str::to_owned);
    let total_seasons = if media_type == MediaType::Series {
        json.get("number_of_seasons")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
    } else {
        None
    };
    Ok(TmdbDetails {
        name,
        year,
        imdb_id,
        total_seasons,
    })
}

async fn tmdb_find_imdb(
    client: &Client,
    imdb_id: &str,
    media_type: MediaType,
    api_key: Option<&str>,
) -> Result<u32> {
    let host = if api_key.is_some() {
        "https://api.themoviedb.org"
    } else {
        "https://db.wecollege.net"
    };
    let mut url = Url::parse(&format!("{host}/3/find/{imdb_id}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("external_source", "imdb_id");
        if let Some(key) = api_key {
            query.append_pair("api_key", key);
        }
    }
    let json = get_metadata_json(client, url).await?;
    let results_key = match media_type {
        MediaType::Movie => "movie_results",
        MediaType::Series => "tv_results",
    };
    json.get(results_key)
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("id"))
        .and_then(tmdb_id_from_value)
        .ok_or_else(|| anyhow!("TMDb id not found for IMDb title"))
}

async fn resolve_title(client: &Client, key: &RequestKey, api_key: Option<&str>) -> Result<Title> {
    // Explicit TMDb ids: metadata is useful for Movy but VidSrc and VixSrc can
    // still work even if the metadata relay is down.
    if let Some(tmdb_raw) = key.base_id.strip_prefix("tmdb:") {
        let tmdb_id: u32 = tmdb_raw.trim().parse().context("invalid TMDb id")?;
        let mut title = Title {
            request: key.clone(),
            tmdb_id,
            imdb_id: None,
            name: None,
            year: None,
            total_seasons: None,
        };
        if let Ok(info) = tmdb_details(client, key.media_type, tmdb_id, api_key).await {
            title.name = info.name;
            title.year = info.year;
            title.imdb_id = info.imdb_id;
            title.total_seasons = info.total_seasons;
        }
        return Ok(title);
    }

    // IMDb ids: Cinemeta supplies the title/year and TMDb mapping Play uses.
    let path = match key.media_type {
        MediaType::Movie => "movie",
        MediaType::Series => "series",
    };
    let meta_url = Url::parse(&format!(
        "https://v3-cinemeta.strem.io/meta/{path}/{}.json",
        key.base_id
    ))?;
    let mut title = Title {
        request: key.clone(),
        tmdb_id: 0,
        imdb_id: Some(key.base_id.clone()),
        name: None,
        year: None,
        total_seasons: None,
    };
    let cinemeta = get_metadata_json(client, meta_url).await;
    match cinemeta {
        Ok(json) => {
            let meta = json.get("meta").unwrap_or(&Value::Null);
            title.name = meta
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            title.year = value_year(&meta["year"])
                .or_else(|| value_year(&meta["released"]))
                .or_else(|| value_year(&meta["releaseInfo"]));
            if let Some(tmdb) = meta.get("moviedb_id").and_then(tmdb_id_from_value) {
                title.tmdb_id = tmdb;
            }
            if let Some(imdb) = meta
                .get("imdb_id")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("tt"))
            {
                title.imdb_id = Some(imdb.to_owned());
            }
            if key.media_type == MediaType::Series {
                if let Some(videos) = meta.get("videos").and_then(Value::as_array) {
                    let max_season = videos
                        .iter()
                        .filter_map(|v| v.get("season").and_then(Value::as_u64))
                        .filter(|s| *s > 0)
                        .max();
                    title.total_seasons = max_season.and_then(|s| u32::try_from(s).ok());
                }
            }
        }
        Err(err) => {
            tracing::debug!(target: "play_engine::resolver", reason = %err, "Cinemeta unavailable")
        }
    }

    if title.tmdb_id == 0 {
        if let Some(imdb) = title.imdb_id.as_deref() {
            if let Ok(id) = tmdb_find_imdb(client, imdb, key.media_type, api_key).await {
                title.tmdb_id = id;
            }
        }
    }
    if title.tmdb_id == 0 {
        bail!("could not map title to TMDb");
    }
    // Fill gaps (or confirm the season count) with TMDb metadata. This is also
    // what lets non-IMDb Play ids work without a configured TMDb key.
    let needs_details = title.name.is_none()
        || title.year.is_none()
        || (key.media_type == MediaType::Series && title.total_seasons.is_none());
    if needs_details {
        if let Ok(details) = tmdb_details(client, key.media_type, title.tmdb_id, api_key).await {
            if title.name.is_none() {
                title.name = details.name;
            }
            if title.year.is_none() {
                title.year = details.year;
            }
            if title.imdb_id.is_none() {
                title.imdb_id = details.imdb_id;
            }
            if title.total_seasons.is_none() {
                title.total_seasons = details.total_seasons;
            }
        }
    }
    Ok(title)
}

async fn verify_candidate(client: &Client, candidate: Candidate) -> Option<StreamChoice> {
    let result: Result<Variant> = async {
        let (_, response) = fetch_follow(
            client,
            Method::GET,
            &candidate.url,
            candidate.agent,
            candidate.referer.as_deref(),
            None,
            Duration::from_secs(6),
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            bail!("playlist HTTP {}", status.as_u16());
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_PLAYLIST_BYTES as u64)
        {
            bail!("playlist exceeds inspect limit");
        }
        let raw = read_limited(response, MAX_PLAYLIST_BYTES, Duration::from_secs(5)).await?;
        let text = String::from_utf8(raw).context("playlist is not UTF-8")?;
        if !text
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("#EXTM3U")
        {
            bail!("response was not an HLS playlist");
        }
        let info = inspect_playlist(&text);
        if info.drm {
            bail!("DRM-protected playlist skipped");
        }
        if info.variants.is_empty() && !info.is_media_playlist {
            bail!("playlist contained no playable variants");
        }
        Ok(info
            .best_variant()
            .cloned()
            .or_else(|| candidate.quality_hint.clone())
            .unwrap_or_default())
    }
    .await;
    match result {
        Ok(variant) => {
            tracing::debug!(
                target: "play_engine::resolver",
                provider = candidate.provider,
                quality = %variant.quality_label(),
                width = variant.width,
                height = variant.height,
                "candidate validated"
            );
            Some(StreamChoice::new(&candidate, variant))
        }
        Err(err) => {
            tracing::debug!(target: "play_engine::resolver", provider = candidate.provider, reason = %err, "candidate failed validation");
            None
        }
    }
}

#[cfg(test)]
fn choose_best(verified: Vec<StreamChoice>, mode: PlaybackMode) -> Option<StreamChoice> {
    if verified.is_empty() {
        return None;
    }
    if mode != PlaybackMode::Proxy {
        let direct: Vec<StreamChoice> = verified
            .iter()
            .filter(|choice| choice.is_direct(mode))
            .cloned()
            .collect();
        if !direct.is_empty() {
            return direct.into_iter().max_by_key(StreamChoice::score);
        }
    }
    if mode == PlaybackMode::Direct {
        return None;
    }
    verified.into_iter().max_by_key(StreamChoice::score)
}

async fn run_provider<F, Fut>(
    id: &'static str,
    health: &ProviderHealthRegistry,
    allowed: Option<&[String]>,
    budget: Duration,
    fut: F,
) -> Vec<Candidate>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Vec<Candidate>>,
{
    if let Some(list) = allowed {
        if !list.iter().any(|x| x.eq_ignore_ascii_case(id)) {
            return Vec::new();
        }
    }
    if !health.is_available(id) {
        return Vec::new();
    }
    let start = Instant::now();
    match tokio::time::timeout(budget, fut()).await {
        Ok(found) => {
            // Completing the provider call healthy is different from finding a
            // match. An anime specialist legitimately returns zero candidates
            // for most films; treating that as an outage used to place useful
            // providers into cooldown after only three ordinary requests.
            health.record(id, true, start.elapsed().as_millis() as u64);
            found
        }
        Err(_) => {
            health.record(id, false, start.elapsed().as_millis() as u64);
            Vec::new()
        }
    }
}

async fn discover_ranked(
    client: &Client,
    title: &Title,
    playback_mode: PlaybackMode,
    health: &ProviderHealthRegistry,
    allowed: Option<&[String]>,
    budget_secs: Option<u64>,
) -> Vec<StreamChoice> {
    let budget = Duration::from_secs(budget_secs.unwrap_or(12).clamp(3, 25));
    let (
        movy_r,
        vix_r,
        vidsrc_r,
        vidfast_r,
        autoembed_r,
        rivestream_r,
        castle_r,
        vidzee_r,
        cinejoy_r,
        miruro_r,
        allanime_r,
    ) = tokio::join!(
        run_provider("movy", health, allowed, budget, || movy::discover(client, title)),
        run_provider("vixsrc", health, allowed, budget, || vixsrc::discover(client, title)),
        run_provider("vidsrc", health, allowed, budget, || vidsrc::discover(client, title)),
        run_provider("vidfast", health, allowed, budget, || vidfast::discover(client, title)),
        run_provider("autoembed", health, allowed, budget, || autoembed::discover(client, title)),
        run_provider("rivestream", health, allowed, budget, || rivestream::discover(client, title)),
        run_provider("castle", health, allowed, budget, || castle::discover(client, title)),
        run_provider("vidzee", health, allowed, budget, || vidzee::discover(client, title)),
        run_provider("cinejoy", health, allowed, budget, || cinejoy::discover(client, title)),
        run_provider("miruro", health, allowed, budget, || miruro::discover(client, title)),
        run_provider("allanime", health, allowed, budget, || allanime::discover(client, title)),
    );
    let mut candidates: Vec<Candidate> = Vec::new();
    for group in [
        movy_r, vix_r, vidsrc_r, vidfast_r, autoembed_r, rivestream_r,
        castle_r, vidzee_r, cinejoy_r, miruro_r, allanime_r,
    ] {
        candidates.extend(group);
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.url.clone()));
    candidates.truncate(20);
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut verified: Vec<StreamChoice> = join_all(
        candidates
            .into_iter()
            .map(|candidate| verify_candidate(client, candidate)),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    if playback_mode != PlaybackMode::Proxy {
        let direct: Vec<StreamChoice> = verified
            .iter()
            .filter(|choice| choice.is_direct(playback_mode))
            .cloned()
            .collect();
        if !direct.is_empty() {
            verified = direct;
        } else if playback_mode == PlaybackMode::Direct {
            return Vec::new();
        }
    }
    verified.sort_by_key(|choice| Reverse(choice.score()));
    verified
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn years_parse_from_common_metadata_formats() {
        assert_eq!(parse_year("1975"), Some(1975));
        assert_eq!(parse_year("2011–2019"), Some(2011));
        assert_eq!(parse_year("2024-03-01"), Some(2024));
        assert_eq!(parse_year("n/a"), None);
        assert_eq!(parse_year("123"), None);
    }

    #[test]
    fn ranking_prefers_4k_then_pixels_then_bitrate() {
        let candidate = |provider| Candidate {
            provider,
            url: "https://cdn.example/master.m3u8".into(),
            agent: Agent::Chrome,
            referer: None,
            direct: DirectMode::ProxyOnly,
            quality_hint: None,
        };
        let make = |provider, w, h, b, codecs: &str| {
            StreamChoice::new(
                &candidate(provider),
                Variant {
                    width: w,
                    height: h,
                    bandwidth: b,
                    codecs: Some(codecs.into()),
                    video_range: None,
                },
            )
        };
        let movy_4k = make("Movy", 3840, 2160, 16_000_000, "avc1.640033,mp4a.40.2");
        let vidsrc_1080 = make("VidSrc", 1920, 812, 4_450_000, "avc1.640028,mp4a.40.2");
        let vix_1080 = make("VixSrc", 1920, 1080, 6_000_000, "avc1.640028,mp4a.40.2");
        let vix_720 = make("VixSrc", 1280, 720, 3_000_000, "avc1.4d401f,mp4a.40.2");
        let movy_1080 = make("Movy", 1920, 1080, 5_000_000, "avc1.640028,mp4a.40.2");
        assert!(movy_4k.score() > vix_1080.score());
        assert!(vix_1080.score() > vidsrc_1080.score());
        assert!(vix_1080.score() > movy_1080.score());
        assert!(movy_1080.score() > vix_720.score());
        assert_eq!(movy_4k.title_label(), "4K UHD · H.264/AAC");
    }

    #[test]
    fn playback_modes_prefer_direct_only_when_requested() {
        let make = |provider, w, h, b, direct_mode| {
            StreamChoice::new(
                &Candidate {
                    provider,
                    url: format!("https://cdn.example/{provider}/master.m3u8"),
                    agent: Agent::Chrome,
                    referer: None,
                    direct: direct_mode,
                    quality_hint: None,
                },
                Variant {
                    width: w,
                    height: h,
                    bandwidth: b,
                    codecs: Some("avc1.640028,mp4a.40.2".into()),
                    video_range: None,
                },
            )
        };
        let candidates = || {
            vec![
                make("Movy", 3840, 2160, 16_000_000, DirectMode::NativeHeaders),
                make("VixSrc", 1280, 720, 2_150_000, DirectMode::Universal),
                make("Castle", 1280, 720, 0, DirectMode::NativeNoHeaders),
                make("VidSrc", 1920, 1080, 4_400_000, DirectMode::ProxyOnly),
            ]
        };
        assert_eq!(
            choose_best(candidates(), PlaybackMode::Auto)
                .unwrap()
                .provider,
            "VixSrc"
        );
        assert_eq!(
            choose_best(candidates(), PlaybackMode::Direct)
                .unwrap()
                .provider,
            "Movy"
        );
        assert_eq!(
            choose_best(candidates(), PlaybackMode::Proxy)
                .unwrap()
                .provider,
            "Movy"
        );

        let relay_only = vec![make("VidSrc", 1920, 1080, 4_400_000, DirectMode::ProxyOnly)];
        assert!(choose_best(relay_only.clone(), PlaybackMode::Direct).is_none());
        assert_eq!(
            choose_best(relay_only, PlaybackMode::Auto)
                .unwrap()
                .provider,
            "VidSrc"
        );
        assert!(choose_best(Vec::new(), PlaybackMode::Auto).is_none());
    }

    #[test]
    fn cache_keys_are_mode_and_filter_aware_without_order_sensitivity() {
        let key = RequestKey::parse("movie", "tt1375666.json").unwrap();
        assert_eq!(
            Resolver::result_cache_key(&key, None, PlaybackMode::Proxy),
            "Movie:tt1375666:proxy:all"
        );
        let requested = vec![" Movy ".to_owned(), "VIDSRC".to_owned(), "movy".to_owned()];
        let sorted = vec!["moyv-wrong".to_owned()];
        assert_eq!(
            Resolver::result_cache_key(&key, Some(&requested), PlaybackMode::Proxy),
            "Movie:tt1375666:proxy:only=movy,vidsrc"
        );
        assert_ne!(
            Resolver::result_cache_key(&key, Some(&requested), PlaybackMode::Proxy),
            Resolver::result_cache_key(&key, Some(&sorted), PlaybackMode::Proxy)
        );
        assert_ne!(
            Resolver::result_cache_key(&key, None, PlaybackMode::Proxy),
            Resolver::result_cache_key(&key, None, PlaybackMode::Direct)
        );
        assert_ne!(
            Resolver::result_cache_key(&key, None, PlaybackMode::Proxy),
            Resolver::result_cache_key(&key, Some(&[]), PlaybackMode::Proxy)
        );
        let episode = RequestKey::parse("series", "tt0944947:1:1.json").unwrap();
        assert_eq!(
            Resolver::result_cache_key(&episode, None, PlaybackMode::Auto),
            "Series:tt0944947:1:1:auto:all"
        );
    }

    #[test]
    fn equal_resolution_prefers_higher_total_bitrate_for_better_audio() {
        let make = |provider, w, h, b| {
            StreamChoice::new(
                &Candidate {
                    provider,
                    url: format!("https://cdn.example/{provider}/master.m3u8"),
                    agent: Agent::Chrome,
                    referer: None,
                    direct: DirectMode::ProxyOnly,
                    quality_hint: None,
                },
                Variant { width: w, height: h, bandwidth: b, codecs: None, video_range: None },
            )
        };
        // A 16 Mbps 3840x1600 master generally carries a healthier audio
        // encode than a 15 Mbps 3840x2160 master with the same 2160p bucket.
        let mut choices = [
            make("VidZee", 3840, 2160, 15_000_000),
            make("Movy", 3840, 1600, 16_053_729),
        ];
        choices.sort_by_key(|choice| Reverse(choice.score()));
        assert_eq!(choices[0].provider, "Movy");
        assert_eq!(choices[0].variant.nominal_height(), 2160);
        assert_eq!(choices[1].variant.nominal_height(), 2160);
    }

    #[test]
    fn lookup_locks_are_shared_while_live_and_expire_when_idle() {
        let config = crate::server::test_config();
        let resolver = Resolver::new(Arc::new(config)).unwrap();
        let first = resolver.key_lock("same-title");
        let second = resolver.key_lock("same-title");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(Arc::strong_count(&first), 2, "map holds a weak reference; callers hold two strong ones");
        drop(first);
        drop(second);
        // A fresh call prunes the dead weak entry instead of leaking it.
        let third = resolver.key_lock("same-title");
        assert_eq!(Arc::strong_count(&third), 1);
    }

    #[tokio::test]
    async fn legitimate_empty_catalogues_do_not_penalize_provider_health() {
        let health = ProviderHealthRegistry::default();
        for _ in 0..6 {
            let found = run_provider(
                "miruro",
                &health,
                None,
                Duration::from_secs(1),
                || async { Vec::<Candidate>::new() },
            )
            .await;
            assert!(found.is_empty());
        }
        let snapshot = health
            .snapshots()
            .into_iter()
            .find(|s| s.id == "miruro")
            .unwrap();
        assert_eq!(snapshot.successes, 6);
        assert_eq!(snapshot.failures, 0);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(snapshot.cooldown_remaining_secs, 0);
        assert!(health.is_available("miruro"));
    }

    #[tokio::test]
    async fn repeated_timeouts_still_open_the_circuit_breaker() {
        let health = ProviderHealthRegistry::default();
        for _ in 0..3 {
            let found = run_provider(
                "movy",
                &health,
                None,
                Duration::from_millis(8),
                || async {
                    std::future::pending::<Vec<Candidate>>().await
                },
            )
            .await;
            assert!(found.is_empty());
        }
        let snapshot = health
            .snapshots()
            .into_iter()
            .find(|s| s.id == "movy")
            .unwrap();
        assert_eq!(snapshot.failures, 3);
        assert_eq!(snapshot.consecutive_failures, 3);
        assert!(!health.is_available("movy"));
        assert!(snapshot.cooldown_remaining_secs > 0);
    }

    #[tokio::test]
    async fn completed_provider_resets_a_previous_failure_streak() {
        let health = ProviderHealthRegistry::default();
        health.record("vidsrc", false, 50);
        health.record("vidsrc", false, 50);
        assert!(health.is_available("vidsrc"));
        let _ = run_provider(
            "vidsrc",
            &health,
            None,
            Duration::from_secs(1),
            || async { Vec::<Candidate>::new() },
        )
        .await;
        let snapshot = health
            .snapshots()
            .into_iter()
            .find(|s| s.id == "vidsrc")
            .unwrap();
        assert_eq!(snapshot.successes, 1);
        assert_eq!(snapshot.failures, 2);
        assert_eq!(snapshot.consecutive_failures, 0);
    }
}
