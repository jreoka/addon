//! Small, dependency-free HLS helpers: enough to inspect a master playlist for
//! ranking and to rewrite every fetchable URI through the playback proxy.

use anyhow::{bail, Context, Result};
use reqwest::Url;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Variant {
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub codecs: Option<String>,
    pub video_range: Option<String>,
}

impl Variant {
    /// A display/ranking bucket that handles cinematic aspect ratios such as
    /// 1920×812 being sold as 1080p.
    pub fn nominal_height(&self) -> u32 {
        let (w, h) = (self.width, self.height);
        if w >= 3000 || h >= 1800 {
            2160
        } else if w >= 2300 || h >= 1300 {
            1440
        } else if w >= 1700 || h >= 950 {
            1080
        } else if w >= 1100 || h >= 650 {
            720
        } else if w >= 700 || h >= 400 {
            480
        } else {
            h
        }
    }

    pub fn quality_label(&self) -> String {
        match self.nominal_height() {
            2160 => "4K UHD".to_owned(),
            1440 => "1440p".to_owned(),
            1080 => "1080p".to_owned(),
            720 => "720p".to_owned(),
            480 if self.height > 480 => format!("{}p", self.height),
            480 => "480p".to_owned(),
            0 => "Auto quality".to_owned(),
            h => format!("{h}p"),
        }
    }

    pub fn hdr(&self) -> bool {
        self.video_range
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("pq") || r.eq_ignore_ascii_case("hlg"))
    }

    /// Human-readable codec summary, e.g. `H.264/AAC`.
    pub fn codec_label(&self) -> Option<String> {
        let codecs = self.codecs.as_deref()?;
        let mut video = None;
        let mut audio = None;
        for raw in codecs.split(',') {
            let c = raw.trim().to_ascii_lowercase();
            if c.starts_with("avc1") || c.starts_with("avc3") {
                video.get_or_insert("H.264");
            } else if c.starts_with("hvc1") || c.starts_with("hev1") {
                video.get_or_insert("H.265/HEVC");
            } else if c.starts_with("av01") {
                video.get_or_insert("AV1");
            } else if c.starts_with("vp09") || c.starts_with("vp9") {
                video.get_or_insert("VP9");
            } else if c.starts_with("mp4v") {
                video.get_or_insert("MPEG-4");
            } else if c.starts_with("mp4a") {
                audio.get_or_insert("AAC");
            } else if c.starts_with("ec-3") {
                audio.get_or_insert("Dolby Digital Plus");
            } else if c.starts_with("ac-3") {
                audio.get_or_insert("Dolby Digital");
            } else if c.starts_with("opus") {
                audio.get_or_insert("Opus");
            } else if c.starts_with("mp3") {
                audio.get_or_insert("MP3");
            } else if c.starts_with("flac") {
                audio.get_or_insert("FLAC");
            }
        }
        match (video, audio) {
            (Some(v), Some(a)) => Some(format!("{v}/{a}")),
            (Some(v), None) => Some(v.to_owned()),
            (None, Some(a)) => Some(a.to_owned()),
            _ => None,
        }
    }

    /// Main quality score. Resolution first, then actual pixel count, then
    /// bitrate, then codec preference (higher is better).
    pub fn ranking_tuple(&self) -> (u32, u64, u64, u8) {
        let codec_rank = match self.codecs.as_deref().unwrap_or("") {
            c if c.contains("avc1") || c.contains("avc3") => 4,
            c if c.contains("av01") => 3,
            c if c.contains("vp09") || c.contains("vp9") => 2,
            c if c.contains("hev") || c.contains("hvc") => 1,
            _ => 0,
        };
        (
            self.nominal_height(),
            self.width as u64 * self.height as u64,
            self.bandwidth,
            codec_rank,
        )
    }

    pub fn display_title(&self) -> String {
        let mut parts = vec![self.quality_label()];
        if self.hdr() {
            parts.push("HDR".to_owned());
        }
        if let Some(codecs) = self.codec_label() {
            parts.push(codecs);
        }
        parts.join(" · ")
    }
}

#[derive(Clone, Debug, Default)]
pub struct PlaylistInfo {
    pub variants: Vec<Variant>,
    pub is_media_playlist: bool,
    pub drm: bool,
}

impl PlaylistInfo {
    pub fn best_variant(&self) -> Option<&Variant> {
        self.variants.iter().max_by_key(|v| v.ranking_tuple())
    }
}

fn parse_attrs(input: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ',' {
                break;
            }
            key.push(c);
            chars.next();
        }
        if chars.peek() == Some(&'=') {
            chars.next();
            while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                chars.next();
            }
            let mut value = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                    value.push(c);
                }
            } else {
                while let Some(&c) = chars.peek() {
                    if c == ',' {
                        break;
                    }
                    value.push(c);
                    chars.next();
                }
                value = value.trim().to_owned();
            }
            attrs.push((key.to_uppercase(), value));
        } else {
            // Tolerate a bare tag attribute.
            for c in chars.by_ref() {
                if c == ',' {
                    break;
                }
            }
        }
    }
    attrs
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn variant_from_attrs(attrs: &[(String, String)]) -> Variant {
    let mut variant = Variant::default();
    if let Some(res) = attr(attrs, "RESOLUTION") {
        if let Some((w, h)) = res.split_once('x') {
            variant.width = w.parse().unwrap_or(0);
            variant.height = h.parse().unwrap_or(0);
        }
    }
    variant.bandwidth = attr(attrs, "BANDWIDTH")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| attr(attrs, "AVERAGE-BANDWIDTH").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    variant.codecs = attr(attrs, "CODECS")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    variant.video_range = attr(attrs, "VIDEO-RANGE")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    variant
}

/// Inspect a master or media playlist. Does not perform any network I/O.
pub fn inspect_playlist(text: &str) -> PlaylistInfo {
    let text = text.trim_start_matches('\u{feff}');
    let mut info = PlaylistInfo::default();
    let mut pending: Option<Variant> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                pending = Some(variant_from_attrs(&parse_attrs(rest)));
            } else if line.starts_with("#EXTINF:") {
                info.is_media_playlist = true;
            } else if line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:") {
                let attrs = parse_attrs(line.split_once(':').map(|x| x.1).unwrap_or(""));
                let method = attr(&attrs, "METHOD")
                    .unwrap_or("NONE")
                    .to_ascii_uppercase();
                let keyformat = attr(&attrs, "KEYFORMAT");
                if method.starts_with("SAMPLE-AES")
                    || keyformat.is_some_and(|f| !f.eq_ignore_ascii_case("identity"))
                {
                    info.drm = true;
                }
            }
        } else if let Some(variant) = pending.take() {
            info.variants.push(variant);
        } else if !info.is_media_playlist {
            // An unexpected free URI outside a EXTINF context is not a variant.
        }
    }
    info
}

/// A hint for the URL suffix shown to the player. The proxy ignores it when
/// fetching; it only helps players pick the right parser/codec for a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceHint {
    Playlist,
    Media,
    Key,
}

fn resolve_http(base: &Url, raw: &str) -> Result<Option<Url>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("data:") {
        return Ok(None);
    }
    if !lower.starts_with("http://")
        && !lower.starts_with("https://")
        && !lower.starts_with('/')
        && !lower.starts_with('.')
        && !lower.starts_with('?')
        && lower.contains(':')
    {
        // A non-HTTP URI scheme in a tag attribute (e.g. skd://). Leave it for
        // the player rather than signing something the proxy cannot fetch.
        return Ok(None);
    }
    let joined = base
        .join(raw)
        .with_context(|| format!("invalid playlist URI {raw:?}"))?;
    if !matches!(joined.scheme(), "http" | "https") {
        bail!("non-HTTP URI in HLS playlist");
    }
    Ok(Some(joined))
}

/// Rewrite every URI in a playlist using `make_url`. The callback receives the
/// absolute upstream URL resolved against the playlist's final URL.
///
/// Handles variant URIs, media segments, EXT-X-MEDIA audio/subtitle URIs,
/// EXT-X-MAP init segments, EXT-X-KEY keys, and EXT-X-PART partial segments.
pub fn rewrite_playlist<F>(playlist: &str, base: &Url, mut make_url: F) -> Result<String>
where
    F: FnMut(&Url, ResourceHint) -> Result<String>,
{
    let text = playlist.trim_start_matches('\u{feff}');
    let is_master = text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("#EXT-X-STREAM-INF:") || line.starts_with("#EXT-X-MEDIA:")
    });
    let mut output = String::with_capacity(playlist.len() * 2);
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            output.push('\n');
            continue;
        }
        if line.starts_with('#') {
            let mut rebuilt = String::with_capacity(line.len() + 100);
            let mut rest = line;
            while let Some(pos) = rest.find("URI=\"") {
                rebuilt.push_str(&rest[..pos + 5]);
                let after = &rest[pos + 5..];
                let Some(end) = after.find('"') else {
                    rebuilt.push_str(after);
                    rest = "";
                    break;
                };
                let raw = &after[..end];
                let hint = if line.starts_with("#EXT-X-KEY:")
                    || line.starts_with("#EXT-X-SESSION-KEY:")
                    || line.starts_with("#EXT-X-PRELOAD-HINT:")
                {
                    ResourceHint::Key
                } else if line.starts_with("#EXT-X-MAP:")
                    || line.starts_with("#EXT-X-PART:")
                    || line.starts_with("#EXT-X-PART-INF:")
                {
                    ResourceHint::Media
                } else {
                    ResourceHint::Playlist
                };
                match resolve_http(base, raw)? {
                    Some(url) => rebuilt.push_str(&make_url(&url, hint)?),
                    None => rebuilt.push_str(raw),
                }
                rebuilt.push('"');
                rest = &after[end + 1..];
            }
            rebuilt.push_str(rest);
            output.push_str(&rebuilt);
            output.push('\n');
        } else {
            let raw = line.trim();
            match resolve_http(base, raw)? {
                Some(url) => {
                    let hint = if is_master {
                        ResourceHint::Playlist
                    } else {
                        ResourceHint::Media
                    };
                    output.push_str(&make_url(&url, hint)?);
                }
                None => output.push_str(raw),
            }
            output.push('\n');
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_highest_quality_with_cinematic_aspect_ratio() {
        let master = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=613459,CODECS=\"mp4a.40.2,avc1.640028\",RESOLUTION=640x270\n\
            low.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2369530,CODECS=\"mp4a.40.2,avc1.640028\",RESOLUTION=1280x542\n\
            medium.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4457983,CODECS=\"mp4a.40.2,avc1.640028\",RESOLUTION=1920x812\n\
            high.m3u8\n";
        let info = inspect_playlist(master);
        assert!(!info.drm);
        assert_eq!(info.best_variant().unwrap().quality_label(), "1080p");
        assert_eq!(
            info.best_variant().unwrap().codec_label().as_deref(),
            Some("H.264/AAC")
        );
        assert_eq!(info.variants.len(), 3);
    }

    #[test]
    fn picks_4k_over_1080_when_bitrates_differ() {
        let master = "#EXT-X-STREAM-INF:BANDWIDTH=6165439,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\n\
            1080.m3u8\n\
            #EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=16212942,RESOLUTION=3840x2160,FRAME-RATE=23.974,CODECS=\"avc1.640033,mp4a.40.2\",VIDEO-RANGE=SDR\n\
            2160.m3u8\n";
        let info = inspect_playlist(master);
        let best = info.best_variant().unwrap();
        assert_eq!(best.quality_label(), "4K UHD");
        assert_eq!(best.width, 3840);
        assert_eq!(best.display_title(), "4K UHD · H.264/AAC");
    }

    #[test]
    fn hdr_and_hevc_labels_work() {
        let v = Variant {
            width: 3840,
            height: 2160,
            bandwidth: 20_000_000,
            codecs: Some("hvc1.2.4.L153,ec-3".to_owned()),
            video_range: Some("PQ".to_owned()),
        };
        assert!(v.hdr());
        assert_eq!(
            v.display_title(),
            "4K UHD · HDR · H.265/HEVC/Dolby Digital Plus"
        );
    }

    #[test]
    fn detects_drm_and_ignores_aes128() {
        let aes = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.php\"\n#EXTINF:5,\na.ts\n";
        let info = inspect_playlist(aes);
        assert!(info.is_media_playlist);
        assert!(!info.drm);
        let widevine = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"urn:uuid:edef8ba9\",URI=\"skd://x\"\n#EXTINF:5,\na.m4s\n";
        assert!(inspect_playlist(widevine).drm);
    }

    #[test]
    fn rewritten_master_resolves_relative_variants_and_media_uris() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",URI=\"audio/en.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6200000,RESOLUTION=1920x1080\n\
            v/1080.m3u8?token=abc\n";
        let base = Url::parse("https://origin.example/show/master.m3u8?sig=1").unwrap();
        let out = rewrite_playlist(master, &base, |u, kind| {
            Ok(format!(
                "https://engine.example/p/{}?up={}",
                if kind == ResourceHint::Playlist {
                    "m3u8"
                } else {
                    "media"
                },
                u
            ))
        })
        .unwrap();
        assert!(out.contains(
            "URI=\"https://engine.example/p/m3u8?up=https://origin.example/show/audio/en.m3u8\""
        ));
        assert!(out.contains(
            "https://engine.example/p/m3u8?up=https://origin.example/show/v/1080.m3u8?token=abc\n"
        ));
        assert!(!out.contains("\n v/1080"));
    }

    #[test]
    fn rewritten_media_resolves_keys_map_and_segments() {
        let media = "#EXTM3U\n\
            #EXT-X-VERSION:6\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"keys/k.bin\",IV=0x1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:6.006,\n\
            /content/page-0.html?token=abc\n";
        let base = Url::parse("https://cdn.example/a/b/index.m3u8?t=1").unwrap();
        let out = rewrite_playlist(media, &base, |u, kind| {
            let prefix = match kind {
                ResourceHint::Playlist => "s.m3u8",
                ResourceHint::Media => "seg",
                ResourceHint::Key => "key.bin",
            };
            Ok(format!(
                "https://engine.example/{prefix}/{}",
                u.path().trim_start_matches('/')
            ))
        })
        .unwrap();
        assert!(out.contains("URI=\"https://engine.example/key.bin/a/b/keys/k.bin\""));
        assert!(out.contains("URI=\"https://engine.example/seg/a/b/init.mp4\""));
        assert!(out.contains("https://engine.example/seg/content/page-0.html\n"));
    }

    #[test]
    fn malformed_resolution_and_unknown_tags_do_not_panic() {
        let weird = "#EXTM3U\r\n#EXT-X-FOO:bar=baz\r\n#EXT-X-STREAM-INF:RESOLUTION=nope,CODECS=unknown\r\nx\r\n";
        let info = inspect_playlist(weird);
        assert_eq!(info.best_variant().unwrap().quality_label(), "Auto quality");
        assert_eq!(info.variants.len(), 1);
    }
}
