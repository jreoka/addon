use std::{net::SocketAddr, time::Duration};

use anyhow::{bail, Context, Result};
use rand::RngCore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackMode {
    Auto,
    Direct,
    Proxy,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub public_url: Option<String>,
    pub token_secret: Vec<u8>,
    pub cache_ttl: Duration,
    pub negative_ttl: Duration,
    pub playback_ttl_secs: u64,
    pub max_lookup_concurrency: usize,
    pub max_playback_connections: usize,
    pub playback_mode: PlaybackMode,
    pub tmdb_api_key: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let host = std::env::var("PLAY_HOST").unwrap_or_else(|_| "0.0.0.0".to_owned());
        let port = env_parse::<u16>("PLAY_PORT", 7070)?;
        let bind: SocketAddr = format!("{host}:{port}")
            .parse()
            .with_context(|| format!("invalid listen address {host}:{port}"))?;

        let public_url = match env_optional("PLAY_PUBLIC_URL") {
            Some(raw) => {
                let trimmed = raw.trim_end_matches('/');
                let parsed =
                    reqwest::Url::parse(trimmed).context("PLAY_PUBLIC_URL must be a URL")?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none()
                    || parsed.username() != ""
                    || parsed.password().is_some()
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || parsed.path() != "/"
                {
                    bail!("PLAY_PUBLIC_URL must be an http(s) origin only");
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };

        let token_secret = match env_optional("PLAY_TOKEN_SECRET") {
            Some(raw) => {
                let bytes = raw.into_bytes();
                if bytes.len() < 32 {
                    bail!("PLAY_TOKEN_SECRET must contain at least 32 characters");
                }
                bytes
            }
            None => {
                let mut bytes = vec![0u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                bytes
            }
        };

        let cache_ttl =
            Duration::from_secs(env_parse::<u64>("PLAY_CACHE_SECONDS", 300)?.clamp(10, 3600));
        let negative_ttl =
            Duration::from_secs(env_parse::<u64>("PLAY_NEGATIVE_CACHE_SECONDS", 30)?.clamp(5, 300));
        let playback_ttl_secs =
            env_parse::<u64>("PLAY_PLAYBACK_TTL_SECONDS", 3 * 3600)?.clamp(60, 6 * 3600);
        let max_lookup_concurrency = env_parse::<usize>("PLAY_MAX_LOOKUPS", 8)?.clamp(1, 128);
        let max_playback_connections =
            env_parse::<usize>("PLAY_MAX_PLAYBACK_CONNECTIONS", 64)?.clamp(1, 4096);
        let tmdb_api_key = env_optional("TMDB_API_KEY");
        let playback_mode = match env_optional("PLAY_PLAYBACK_MODE")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("proxy") => PlaybackMode::Proxy,
            Some("auto") => PlaybackMode::Auto,
            Some("direct") => PlaybackMode::Direct,
            Some(other) => {
                bail!("PLAY_PLAYBACK_MODE must be auto, direct or proxy (got {other:?})")
            }
        };

        Ok(Self {
            bind,
            public_url,
            token_secret,
            cache_ttl,
            negative_ttl,
            playback_ttl_secs,
            max_lookup_concurrency,
            max_playback_connections,
            playback_mode,
            tmdb_api_key,
        })
    }
}

fn env_optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn env_parse<T>(name: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match env_optional(name) {
        Some(raw) => raw
            .parse::<T>()
            .with_context(|| format!("invalid value for {name}")),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parse_reports_bad_values() {
        std::env::set_var("PLAY_TEST_NUMBER_9D12", "not-a-number");
        assert!(env_parse::<u16>("PLAY_TEST_NUMBER_9D12", 7070).is_err());
        std::env::remove_var("PLAY_TEST_NUMBER_9D12");
    }
}
