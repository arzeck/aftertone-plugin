//! Native YouTube Music InnerTube Search Client
//! Queries music.youtube.com using WEB_REMIX client context with zero external dependencies.

use regex::Regex;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT_LANGUAGE, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

static DURATION_RE: OnceLock<Regex> = OnceLock::new();
static PACKAGING_RE: OnceLock<Regex> = OnceLock::new();
static GOOGLE_THUMB_RE: OnceLock<Regex> = OnceLock::new();

fn duration_re() -> &'static Regex {
    DURATION_RE.get_or_init(|| Regex::new(r"^\d{1,2}:\d{2}(?::\d{2})?$").unwrap())
}

fn packaging_re() -> &'static Regex {
    PACKAGING_RE.get_or_init(|| {
        Regex::new(r"(?i)\s*[\(\[]\s*(?:official\s+(?:music\s+)?(?:video|audio)|music\s+video|lyric(?:s)?(?:\s+video)?|visualizer|audio\s+track|full\s+song|album\s+version|hd|4k|hq)[\)\]]").unwrap()
    })
}

fn google_thumb_re() -> &'static Regex {
    GOOGLE_THUMB_RE.get_or_init(|| Regex::new(r"=w\d+-h\d+").unwrap())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InnertubeTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration: i64,
    pub thumbnail: String,
    pub album: Option<String>,
}

pub struct InnerTubeClient {
    client: Client,
}

impl Default for InnerTubeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl InnerTubeClient {
    pub fn new() -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36"),
        );
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ORIGIN,
            HeaderValue::from_static("https://music.youtube.com"),
        );
        headers.insert(
            REFERER,
            HeaderValue::from_static("https://music.youtube.com/"),
        );

        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(10))
            .tcp_nodelay(true)
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_default();

        Self { client }
    }

    fn client_context() -> Value {
        json!({
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20250101.01.00",
                "hl": "en",
                "gl": "US"
            }
        })
    }

    fn parse_duration(s: &str) -> i64 {
        let parts: Vec<&str> = s.split(':').collect();
        match parts.len() {
            2 => {
                let m: i64 = parts[0].parse().unwrap_or(0);
                let sec: i64 = parts[1].parse().unwrap_or(0);
                m * 60 + sec
            }
            3 => {
                let h: i64 = parts[0].parse().unwrap_or(0);
                let m: i64 = parts[1].parse().unwrap_or(0);
                let sec: i64 = parts[2].parse().unwrap_or(0);
                h * 3600 + m * 60 + sec
            }
            _ => 0,
        }
    }

    fn clean_title(raw: &str) -> String {
        packaging_re().replace_all(raw, "").trim().to_string()
    }

    fn get_high_res_thumb(thumbnails: Option<&Vec<Value>>, fallback_id: &str) -> String {
        if let Some(thumbs) = thumbnails {
            if let Some(last) = thumbs.last() {
                if let Some(mut url) = last
                    .get("url")
                    .and_then(|u| u.as_str())
                    .map(|s| s.to_string())
                {
                    if url.contains("googleusercontent.com") {
                        url = google_thumb_re().replace(&url, "=w544-h544").to_string();
                    }
                    if url.starts_with("//") {
                        url = format!("https:{}", url);
                    }
                    if !url.is_empty() {
                        return url;
                    }
                }
            }
        }
        if !fallback_id.is_empty() {
            format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", fallback_id)
        } else {
            String::new()
        }
    }

    fn parse_track_item(renderer: &Value) -> Option<InnertubeTrack> {
        let item = renderer
            .get("musicResponsiveListItemRenderer")
            .unwrap_or(renderer);
        let flex_cols = item.get("flexColumns")?.as_array()?;
        if flex_cols.is_empty() {
            return None;
        }

        let col0_runs = flex_cols[0]
            .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")?
            .as_array()?;
        let raw_title = col0_runs
            .iter()
            .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("");
        if raw_title.is_empty() {
            return None;
        }
        let title = Self::clean_title(&raw_title);

        let video_id = item
            .pointer("/playlistItemData/videoId")
            .and_then(|v| v.as_str())
            .or_else(|| {
                col0_runs
                    .first()
                    .and_then(|r| r.pointer("/navigationEndpoint/watchEndpoint/videoId"))
                    .and_then(|v| v.as_str())
            })
            .or_else(|| {
                item.pointer("/navigationEndpoint/watchEndpoint/videoId")
                    .and_then(|v| v.as_str())
            })?
            .to_string();

        let mut artist = "Unknown Artist".to_string();
        let mut duration_str = String::new();
        let mut album = None;

        if flex_cols.len() > 1 {
            if let Some(col1_runs) = flex_cols[1]
                .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                .and_then(|r| r.as_array())
            {
                let parts: Vec<String> = col1_runs
                    .iter()
                    .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "•")
                    .collect();

                if let Some(first) = parts.first() {
                    artist = first.clone();
                }

                for p in parts.iter().skip(1) {
                    if duration_re().is_match(p) {
                        duration_str = p.clone();
                    } else if album.is_none()
                        && !p.to_lowercase().contains("views")
                        && !p.to_lowercase().contains("plays")
                        && !p.to_lowercase().contains("song")
                    {
                        album = Some(p.clone());
                    }
                }
            }
        }

        if duration_str.is_empty() {
            if let Some(fixed) = item
                .pointer(
                    "/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text/runs/0/text",
                )
                .and_then(|t| t.as_str())
            {
                duration_str = fixed.to_string();
            }
        }

        let duration = Self::parse_duration(&duration_str);
        let thumbs = item
            .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
            .and_then(|t| t.as_array());
        let thumbnail = Self::get_high_res_thumb(thumbs, &video_id);

        Some(InnertubeTrack {
            id: video_id,
            title,
            artist,
            duration,
            thumbnail,
            album,
        })
    }

    /// Searches YouTube Music catalogue for songs and tracks.
    pub async fn search(
        &self,
        query: &str,
    ) -> Result<Vec<InnertubeTrack>, Box<dyn std::error::Error + Send + Sync>> {
        let clean_q = query.trim();
        if clean_q.is_empty() {
            return Ok(Vec::new());
        }

        let payload = json!({
            "context": Self::client_context(),
            "query": clean_q
        });

        let res = self
            .client
            .post("https://music.youtube.com/youtubei/v1/search?alt=json")
            .json(&payload)
            .send()
            .await?;

        let root: Value = res.json().await?;
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();

        fn walk_search(node: &Value, tracks: &mut Vec<InnertubeTrack>, seen: &mut HashSet<String>) {
            if let Some(track) = InnerTubeClient::parse_track_item(node) {
                if seen.insert(track.id.clone()) {
                    tracks.push(track);
                }
                return;
            }
            if let Some(arr) = node.as_array() {
                for item in arr {
                    walk_search(item, tracks, seen);
                }
            } else if let Some(obj) = node.as_object() {
                for val in obj.values() {
                    walk_search(val, tracks, seen);
                }
            }
        }

        walk_search(&root, &mut tracks, &mut seen);
        Ok(tracks)
    }
}
