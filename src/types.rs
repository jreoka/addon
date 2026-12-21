use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaType {
    Movie,
    Series,
}

impl MediaType {
    pub fn provider_path(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "tv",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RequestKey {
    pub media_type: MediaType,
    pub base_id: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

impl RequestKey {
    pub fn parse(kind: &str, id_with_suffix: &str) -> Option<Self> {
        let raw = id_with_suffix
            .strip_suffix(".json")
            .unwrap_or(id_with_suffix);
        let media_type = match kind {
            "movie" => MediaType::Movie,
            "series" => MediaType::Series,
            _ => return None,
        };
        let (base_id, season, episode) = match media_type {
            MediaType::Movie => {
                if raw.contains(':') && !raw.starts_with("tmdb:") {
                    return None;
                }
                (raw.to_owned(), None, None)
            }
            MediaType::Series => {
                let mut parts = raw.rsplitn(3, ':');
                let episode = parts.next()?.parse::<u32>().ok()?;
                let season = parts.next()?.parse::<u32>().ok()?;
                let base = parts.next()?;
                if season > 1000 || episode == 0 || episode > 10000 {
                    return None;
                }
                (base.to_owned(), Some(season), Some(episode))
            }
        };
        let valid = match base_id.strip_prefix("tt") {
            Some(digits) => {
                !digits.is_empty()
                    && digits.len() <= 16
                    && digits.bytes().all(|b| b.is_ascii_digit())
            }
            None => match base_id.strip_prefix("tmdb:") {
                Some(digits) => {
                    !digits.is_empty()
                        && digits.len() <= 16
                        && digits.bytes().all(|b| b.is_ascii_digit())
                }
                None => false,
            },
        };
        valid.then_some(Self {
            media_type,
            base_id,
            season,
            episode,
        })
    }

    pub fn cache_key(&self) -> String {
        match (self.season, self.episode) {
            (Some(s), Some(e)) => format!("{:?}:{}:{}:{}", self.media_type, self.base_id, s, e),
            _ => format!("{:?}:{}", self.media_type, self.base_id),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Title {
    pub request: RequestKey,
    pub tmdb_id: u32,
    pub imdb_id: Option<String>,
    pub name: Option<String>,
    pub year: Option<u32>,
    pub total_seasons: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Chrome,
    Movy,
    VidZee,
    Cinejoy,
    MiruroSun,
    VidFast,
    AutoEmbed,
    RiveStream,
    AllAnime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectMode {
    Universal,
    NativeHeaders,
    NativeNoHeaders,
    ProxyOnly,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub provider: &'static str,
    pub url: String,
    pub agent: Agent,
    pub referer: Option<String>,
    pub direct: DirectMode,
    pub quality_hint: Option<crate::hls::Variant>,
}
