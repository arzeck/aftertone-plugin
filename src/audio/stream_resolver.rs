//! AfterTone Stream Resolver for BitChord Addon
//! Resolves 320kbps JioSaavn CDN streams and YouTube audio streams via yt-dlp.

use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::RwLock;

use super::des_cipher::decrypt_saavn_media_url;

const CACHE_TTL: Duration = Duration::from_secs(30 * 60); // 30 minutes
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

static PAREN_RE: OnceLock<Regex> = OnceLock::new();
static ARTIST_SPLIT_RE: OnceLock<Regex> = OnceLock::new();
static RENDITION_RE: OnceLock<Regex> = OnceLock::new();

fn paren_re() -> &'static Regex {
    PAREN_RE.get_or_init(|| Regex::new(r"\([^)]*\)|\[[^\]]*\]").unwrap())
}

fn artist_split_re() -> &'static Regex {
    ARTIST_SPLIT_RE.get_or_init(|| Regex::new(r"(?i)[,&/]|(?:\b(?:feat|ft|vs|x)\b)").unwrap())
}

fn rendition_re() -> &'static Regex {
    RENDITION_RE
        .get_or_init(|| Regex::new(r"(?i)_(?:48|96|160|320)\.(mp4|aac|mp3)($|[?#])").unwrap())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum AudioQuality {
    #[default]
    High,
    Medium,
    Low,
}

impl AudioQuality {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "96" | "96kbps" => Self::Low,
            "medium" | "med" | "160" | "160kbps" => Self::Medium,
            _ => Self::High,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
        }
    }

    pub fn target_saavn_kbps(&self, supports_320: bool) -> u32 {
        match self {
            Self::High => {
                if supports_320 {
                    320
                } else {
                    160
                }
            }
            Self::Medium => 160,
            Self::Low => 96,
        }
    }

    pub fn yt_dlp_format(&self) -> &'static str {
        match self {
            Self::High | Self::Medium => "140/251/ba/bestaudio",
            Self::Low => "249/250/139/140/ba/bestaudio",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamSource {
    JioSaavn,
    YouTube,
}

#[derive(Debug, Clone)]
pub struct ResolvedStream {
    pub url: String,
    pub source: StreamSource,
    pub format: String,
    pub codec: String,
    pub mime_type: String,
    pub quality: String,
    pub bitrate_bps: u32,
    pub sample_rate_hz: u32,
}

#[derive(Debug, Clone)]
pub struct SaavnTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_sec: i64,
    pub artwork_url: String,
    pub encrypted_media_url: String,
    pub supports_320: bool,
}

struct CacheEntry {
    resolved: ResolvedStream,
    expires_at: Instant,
}

pub struct StreamResolver {
    client: Client,
    cache: Arc<RwLock<HashMap<String, CacheEntry>>>,
}

impl Default for StreamResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamResolver {
    pub fn new() -> Self {
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(8))
                .tcp_nodelay(true)
                .pool_max_idle_per_host(8)
                .pool_idle_timeout(Duration::from_secs(90))
                .build()
                .unwrap_or_default(),
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Pre-warms DNS and TLS session to JioSaavn so the first search is fast.
    pub async fn warm_up(&self) {
        self.keep_alive().await;
    }

    /// Lightweight HEAD ping to keep DNS/TLS connections warm without running a search query.
    pub async fn keep_alive(&self) {
        let _ = self
            .client
            .head("https://www.jiosaavn.com/")
            .header("User-Agent", USER_AGENT)
            .send()
            .await;
    }

    pub async fn get_cached(&self, key: &str) -> Option<ResolvedStream> {
        let now = Instant::now();
        let cache = self.cache.read().await;
        cache.get(key).and_then(|entry| {
            if entry.expires_at > now {
                Some(entry.resolved.clone())
            } else {
                None
            }
        })
    }

    pub async fn put_cached(&self, key: String, resolved: ResolvedStream) {
        let mut cache = self.cache.write().await;
        if cache.len() > 512 {
            let now = Instant::now();
            cache.retain(|_, v| v.expires_at > now);
        }
        cache.insert(
            key,
            CacheEntry {
                resolved,
                expires_at: Instant::now() + CACHE_TTL,
            },
        );
    }

    /// Decrypts a JioSaavn encrypted_media_url and upgrades/caps its rendition for the requested quality.
    pub fn build_saavn_stream(encrypted_url: &str, supports_320: bool) -> Option<ResolvedStream> {
        Self::build_saavn_stream_with_quality(encrypted_url, supports_320, AudioQuality::High)
    }

    pub fn build_saavn_stream_with_quality(
        encrypted_url: &str,
        supports_320: bool,
        quality: AudioQuality,
    ) -> Option<ResolvedStream> {
        let decrypted = decrypt_saavn_media_url(encrypted_url);
        if decrypted.is_empty() || !decrypted.starts_with("http") {
            return None;
        }

        let kbps = quality.target_saavn_kbps(supports_320);
        let final_url = rendition_re()
            .replace(&decrypted, format!("_{}.$1$2", kbps))
            .to_string();

        let is_mp3 = final_url.to_lowercase().contains(".mp3");
        let (format, codec, mime_type) = if is_mp3 {
            ("mp3", "mp3", "audio/mpeg")
        } else {
            ("m4a", "aac", "audio/mp4")
        };

        Some(ResolvedStream {
            url: final_url,
            source: StreamSource::JioSaavn,
            format: format.to_string(),
            codec: codec.to_string(),
            mime_type: mime_type.to_string(),
            quality: format!("{}kbps", kbps),
            bitrate_bps: kbps * 1_000,
            sample_rate_hz: 44_100,
        })
    }

    /// Infers format/codec/bitrate metadata from a resolved YouTube videoplayback URL.
    pub fn build_youtube_stream(stream_url: String) -> ResolvedStream {
        let lower = stream_url.to_lowercase();
        let is_webm = lower.contains("itag=251")
            || lower.contains("itag=250")
            || lower.contains("itag=249")
            || lower.contains("mime=audio%2fwebm")
            || lower.contains("mime=audio/webm");

        if is_webm {
            ResolvedStream {
                url: stream_url,
                source: StreamSource::YouTube,
                format: "opus".to_string(),
                codec: "opus".to_string(),
                mime_type: "audio/webm".to_string(),
                quality: "HIGH".to_string(),
                bitrate_bps: 160_000,
                sample_rate_hz: 48_000,
            }
        } else {
            ResolvedStream {
                url: stream_url,
                source: StreamSource::YouTube,
                format: "m4a".to_string(),
                codec: "aac".to_string(),
                mime_type: "audio/mp4".to_string(),
                quality: "HIGH".to_string(),
                bitrate_bps: 128_000,
                sample_rate_hz: 44_100,
            }
        }
    }

    /// Resolves YouTube audio stream URL using yt-dlp with player client extraction.
    pub async fn resolve_youtube_stream_url(video_id: &str) -> Option<ResolvedStream> {
        Self::resolve_youtube_stream_url_with_quality(video_id, AudioQuality::High).await
    }

    pub async fn resolve_youtube_stream_url_with_quality(
        video_id: &str,
        quality: AudioQuality,
    ) -> Option<ResolvedStream> {
        let clean_id = video_id.trim();
        let yt_url = build_validated_youtube_url(clean_id)?;

        let mut cmd = Command::new("yt-dlp");
        cmd.args([
            "--force-ipv4",
            "--no-playlist",
            "--no-warnings",
            "-g",
            "-f",
            quality.yt_dlp_format(),
            "--extractor-args",
            "youtube:player_client=visionos,android_creator,web_creator",
            "--",
            &yt_url,
        ]);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let output = cmd.output().await.ok()?;

        if !output.status.success() {
            return None;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();

        let stream_url = lines
            .iter()
            .find(|l| l.contains("videoplayback") && !l.contains(".m3u8"))
            .or_else(|| lines.iter().find(|l| !l.contains(".m3u8")))
            .or_else(|| lines.first())?;

        if stream_url.starts_with("http://") || stream_url.starts_with("https://") {
            Some(Self::build_youtube_stream((*stream_url).to_string()))
        } else {
            None
        }
    }

    /// Searches JioSaavn API and returns structured track metadata.
    pub async fn search_saavn(&self, query: &str, limit: usize) -> Vec<SaavnTrack> {
        let clean_q = query.trim();
        if clean_q.is_empty() {
            return Vec::new();
        }

        let encoded_q: String = url::form_urlencoded::byte_serialize(clean_q.as_bytes()).collect();
        let endpoint = format!(
            "https://www.jiosaavn.com/api.php?__call=search.getResults&_format=json&api_version=4&ctx=android&q={}&n={}",
            encoded_q, limit
        );

        let res = match self
            .client
            .get(&endpoint)
            .header("User-Agent", USER_AGENT)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            _ => return Vec::new(),
        };

        let json_val: serde_json::Value = match res.json().await {
            Ok(v) => v,
            _ => return Vec::new(),
        };

        let results = match json_val.get("results").and_then(|r| r.as_array()) {
            Some(arr) => arr,
            None => return Vec::new(),
        };

        results
            .iter()
            .filter_map(|song| {
                let id = song.get("id").and_then(|v| v.as_str())?.trim().to_string();
                let title = decode_html_entities(
                    song.get("title")
                        .and_then(|v| v.as_str())
                        .or_else(|| song.get("song").and_then(|v| v.as_str()))?,
                );
                let more_info = song.get("more_info")?;
                let enc_url = more_info
                    .get("encrypted_media_url")
                    .and_then(|u| u.as_str())
                    .filter(|s| !s.is_empty())?
                    .to_string();

                let artist = extract_saavn_artists(song, more_info);
                let album = decode_html_entities(
                    more_info
                        .get("album")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                let duration_sec = more_info
                    .get("duration")
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    })
                    .unwrap_or(0);
                let artwork_url = song
                    .get("image")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .replace("150x150", "500x500")
                    .replace("50x50", "500x500");
                let supports_320 = more_info
                    .get("320kbps")
                    .map(|v| v == "true" || v == true)
                    .unwrap_or(false);

                Some(SaavnTrack {
                    id,
                    title,
                    artist,
                    album,
                    duration_sec,
                    artwork_url,
                    encrypted_media_url: enc_url,
                    supports_320,
                })
            })
            .collect()
    }

    /// Resolves high-bitrate audio stream for a track from JioSaavn CDN.
    pub async fn resolve_jiosaavn_stream(
        &self,
        title: &str,
        artist: &str,
        video_id: Option<&str>,
    ) -> Option<ResolvedStream> {
        self.resolve_jiosaavn_stream_with_quality(title, artist, video_id, AudioQuality::High)
            .await
    }

    pub async fn resolve_jiosaavn_stream_with_quality(
        &self,
        title: &str,
        artist: &str,
        video_id: Option<&str>,
        quality: AudioQuality,
    ) -> Option<ResolvedStream> {
        let cache_key = match video_id {
            Some(vid) if !vid.trim().is_empty() => {
                format!("saavn:{}:{}", vid.trim(), quality.as_str())
            }
            _ => format!(
                "saavn:{}:::{}:{}",
                title.trim(),
                artist.trim(),
                quality.as_str()
            ),
        };

        if let Some(cached) = self.get_cached(&cache_key).await {
            return Some(cached);
        }

        let clean_title = paren_re()
            .replace_all(title, "")
            .replace(['®', '™'], "")
            .trim()
            .to_string();
        let clean_artist = artist.replace(['®', '™'], "").trim().to_string();
        let primary_artist = artist_split_re()
            .split(&clean_artist)
            .next()
            .unwrap_or("")
            .trim()
            .to_string();

        let mut candidates = Vec::new();
        if !clean_title.is_empty() && !primary_artist.is_empty() {
            candidates.push(format!("{} {}", clean_title, primary_artist));
        }
        if !clean_title.is_empty() && !clean_artist.is_empty() && clean_artist != primary_artist {
            candidates.push(format!("{} {}", clean_title, clean_artist));
        }
        if !clean_title.is_empty() {
            candidates.push(clean_title);
        }

        for query in candidates {
            let tracks = self.search_saavn(&query, 5).await;
            for track in tracks {
                if let Some(resolved) = Self::build_saavn_stream_with_quality(
                    &track.encrypted_media_url,
                    track.supports_320,
                    quality,
                ) {
                    self.put_cached(cache_key, resolved.clone()).await;
                    return Some(resolved);
                }
            }
        }

        None
    }

    /// Resolves both JioSaavn and YouTube streams concurrently and returns whichever finishes first.
    pub async fn resolve_fastest_stream(
        &self,
        cache_key: &str,
        title: &str,
        artist: &str,
        video_id: Option<&str>,
    ) -> Option<ResolvedStream> {
        self.resolve_fastest_stream_with_quality(
            cache_key,
            title,
            artist,
            video_id,
            AudioQuality::High,
        )
        .await
    }

    pub async fn resolve_fastest_stream_with_quality(
        &self,
        cache_key: &str,
        title: &str,
        artist: &str,
        video_id: Option<&str>,
        quality: AudioQuality,
    ) -> Option<ResolvedStream> {
        if let Some(cached) = self.get_cached(cache_key).await {
            return Some(cached);
        }

        let has_saavn_target = !title.trim().is_empty();
        let yt_vid = video_id.and_then(|v| {
            let trimmed = v.trim();
            if is_youtube_video_id(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        });

        let resolved = match (has_saavn_target, yt_vid) {
            (true, Some(vid)) => {
                let saavn_fut =
                    self.resolve_jiosaavn_stream_with_quality(title, artist, Some(&vid), quality);
                let yt_fut = Self::resolve_youtube_stream_url_with_quality(&vid, quality);

                tokio::pin!(saavn_fut);
                tokio::pin!(yt_fut);

                tokio::select! {
                    saavn_res = &mut saavn_fut => {
                        if let Some(res) = saavn_res {
                            Some(res)
                        } else {
                            yt_fut.await
                        }
                    }
                    yt_res = &mut yt_fut => {
                        if let Some(res) = yt_res {
                            Some(res)
                        } else {
                            saavn_fut.await
                        }
                    }
                }
            }
            (true, None) => {
                self.resolve_jiosaavn_stream_with_quality(title, artist, video_id, quality)
                    .await
            }
            (false, Some(vid)) => {
                Self::resolve_youtube_stream_url_with_quality(&vid, quality).await
            }
            (false, None) => None,
        };

        if let Some(ref res) = resolved {
            self.put_cached(cache_key.to_string(), res.clone()).await;
        }
        resolved
    }
}

pub fn is_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Validates a YouTube video ID and returns an allowlisted HTTPS watch URL.
pub fn build_validated_youtube_url(video_id: &str) -> Option<String> {
    if !is_youtube_video_id(video_id) {
        return None;
    }
    let candidate = format!("https://www.youtube.com/watch?v={}", video_id);
    if is_allowed_youtube_url(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

/// Returns true only for HTTPS URLs pointing to an allowlisted YouTube host.
pub fn is_allowed_youtube_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    matches!(
        parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
        Some("www.youtube.com" | "youtube.com" | "music.youtube.com")
    )
}

fn extract_saavn_artists(song: &serde_json::Value, more_info: &serde_json::Value) -> String {
    if let Some(primary) = more_info
        .pointer("/artistMap/primary_artists")
        .and_then(|v| v.as_array())
    {
        let names: Vec<String> = primary
            .iter()
            .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
            .map(decode_html_entities)
            .filter(|s| !s.is_empty())
            .collect();
        if !names.is_empty() {
            return names.join(", ");
        }
    }

    if let Some(subtitle) = song.get("subtitle").and_then(|v| v.as_str()) {
        let cleaned = decode_html_entities(subtitle);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }

    more_info
        .get("music")
        .and_then(|v| v.as_str())
        .map(decode_html_entities)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown Artist".to_string())
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_string()
}
