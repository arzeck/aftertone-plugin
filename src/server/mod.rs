//! BitChord Addon HTTP Server & Byte-Range Audio Proxy

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::TryStreamExt;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;
use tracing::{debug, info, warn};

use crate::audio::{
    is_youtube_video_id, try_serve_from_buffer, AudioStreamCache, ResolvedStream, StreamResolver,
};
use crate::innertube::InnerTubeClient;
use crate::network::is_loopback_host;

const TRACK_CACHE_TTL: Duration = Duration::from_secs(60 * 60); // 1 hour
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(5 * 60); // 5 minutes
const INNERTUBE_SEARCH_BUDGET_WITH_SAAVN: Duration = Duration::from_millis(850);
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct CachedTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_sec: i64,
    pub video_id: Option<String>,
    pub saavn_encrypted_url: Option<String>,
    pub supports_320: bool,
    pub expires_at: Instant,
}

#[derive(Clone)]
struct CachedSearchEntry {
    tracks: Vec<serde_json::Value>,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pub innertube: Arc<InnerTubeClient>,
    pub resolver: Arc<StreamResolver>,
    pub http_client: Client,
    pub stream_cache: Arc<AudioStreamCache>,
    pub track_cache: Arc<RwLock<HashMap<String, CachedTrack>>>,
    search_cache: Arc<RwLock<HashMap<String, CachedSearchEntry>>>,
    pub default_host: String,
    pub tailscale_host: Option<String>,
}

impl AppState {
    pub fn new(default_host: String) -> Self {
        let http_client = Client::builder()
            .timeout(Duration::from_secs(30))
            .tcp_nodelay(true)
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_default();

        let stream_cache = Arc::new(AudioStreamCache::new(http_client.clone()));

        Self {
            innertube: Arc::new(InnerTubeClient::new()),
            resolver: Arc::new(StreamResolver::new()),
            http_client,
            stream_cache,
            track_cache: Arc::new(RwLock::new(HashMap::new())),
            search_cache: Arc::new(RwLock::new(HashMap::new())),
            default_host,
            tailscale_host: None,
        }
    }

    pub fn with_tailscale_host(mut self, tailscale_host: Option<String>) -> Self {
        self.tailscale_host = tailscale_host;
        self
    }

    pub async fn warm_up(&self) {
        self.resolver.warm_up().await;
    }

    pub async fn cache_track(&self, track: CachedTrack) {
        let mut cache = self.track_cache.write().await;
        if cache.len() > 1024 {
            let now = Instant::now();
            cache.retain(|_, v| v.expires_at > now);
        }
        cache.insert(track.id.clone(), track);
    }

    pub async fn get_cached_track(&self, id: &str) -> Option<CachedTrack> {
        let now = Instant::now();
        let cache = self.track_cache.read().await;
        cache.get(id).and_then(|t| {
            if t.expires_at > now {
                Some(t.clone())
            } else {
                None
            }
        })
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/manifest.json", get(manifest_handler))
        .route("/search", get(search_handler))
        .route("/stream/:id", get(stream_metadata_handler))
        .route("/api/stream", get(proxy_stream_handler).head(proxy_stream_handler))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn healthz_handler(State(state): State<AppState>) -> Json<serde_json::Value> {
    let commit = crate::updater::current_commit();
    Json(serde_json::json!({
        "ok": true,
        "host": state.default_host,
        "tailscale": state.tailscale_host.is_some(),
        "commit": commit,
    }))
}

async fn manifest_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "id": "aftertone-plugin",
        "name": "AfterTone Plugin (JioSaavn 320kbps + YouTube)",
        "version": "1.0.0",
        "resources": ["search", "stream"],
        "settings": [
            {
                "key": "quality",
                "default": "HIGH",
                "options": [
                    { "value": "HIGH", "label": "320kbps / Best Audio" }
                ]
            }
        ],
        "allowDownloads": true,
        "bitchordAuth": false
    }))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub quality: String,
}

#[derive(Deserialize)]
pub struct StreamMetaQuery {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub quality: String,
}

#[derive(Deserialize)]
pub struct ProxyStreamQuery {
    pub key: Option<String>,
    pub id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub url: Option<String>,
}

fn extract_host<'a>(headers: &'a HeaderMap, state: &'a AppState) -> &'a str {
    let header_host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    if let Some(ref ts_host) = state.tailscale_host {
        return match header_host {
            Some(h) if !is_loopback_host(h) => h,
            _ => ts_host.as_str(),
        };
    }

    header_host.unwrap_or(&state.default_host)
}

fn encode_param(val: &str) -> String {
    url::form_urlencoded::byte_serialize(val.as_bytes()).collect()
}

async fn search_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> Json<serde_json::Value> {
    let q = query.q.trim();
    let title = query.title.trim();
    let artist = query.artist.trim();
    if q.is_empty() && title.is_empty() {
        return Json(serde_json::json!({ "tracks": [] }));
    }

    let host = extract_host(&headers, &state);
    let cache_key = format!(
        "{}|{}|{}|{}",
        host,
        q.to_lowercase(),
        title.to_lowercase(),
        artist.to_lowercase()
    );

    {
        let now = Instant::now();
        let sc = state.search_cache.read().await;
        if let Some(entry) = sc.get(&cache_key) {
            if entry.expires_at > now {
                return Json(serde_json::json!({ "tracks": entry.tracks }));
            }
        }
    }

    let yt_query = if !q.is_empty() {
        q.to_string()
    } else {
        format!("{} {}", title, artist).trim().to_string()
    };

    let saavn_query = if !title.is_empty() {
        format!("{} {}", title, artist).trim().to_string()
    } else {
        yt_query.clone()
    };

    debug!(query = %yt_query, saavn_query = %saavn_query, "BitChord addon search");

    let is_playback_lookup = !title.is_empty();

    let resolver = Arc::clone(&state.resolver);
    let innertube = Arc::clone(&state.innertube);
    let saavn_fut = async move { resolver.search_saavn(&saavn_query, 10).await };
    let yt_task = tokio::spawn(async move { innertube.search(&yt_query).await.ok() });

    let saavn_res = saavn_fut.await;

    // For BitChord playback lookups (title+artist provided), return JioSaavn results immediately
    // without waiting 3-5s on YouTube InnerTube whenever JioSaavn returned matches.
    let yt_res = if is_playback_lookup && !saavn_res.is_empty() {
        yt_task.abort();
        None
    } else if !saavn_res.is_empty() {
        // For interactive user searches, give InnerTube a short budget after JioSaavn arrives.
        match tokio::time::timeout(INNERTUBE_SEARCH_BUDGET_WITH_SAAVN, yt_task).await {
            Ok(Ok(res)) => res,
            _ => None,
        }
    } else {
        yt_task.await.ok().flatten()
    };

    let mut tracks = Vec::new();
    let expiry = Instant::now() + TRACK_CACHE_TTL;

    for item in saavn_res {
        let track_id = format!("saavn:{}", item.id);
        let quality_label = if item.supports_320 { "320kbps" } else { "160kbps" };
        let stream_url = format!("http://{}/api/stream?key={}", host, encode_param(&track_id));

        // Pre-decrypt and cache the upstream URL right away so /stream/:id is 0ms.
        if let Some(resolved) =
            StreamResolver::build_saavn_stream(&item.encrypted_media_url, item.supports_320)
        {
            state
                .resolver
                .put_cached(track_id.clone(), resolved)
                .await;
        }

        tracks.push(serde_json::json!({
            "id": track_id,
            "title": item.title,
            "artist": item.artist,
            "album": item.album,
            "duration": item.duration_sec as f64,
            "artworkURL": item.artwork_url,
            "format": "m4a",
            "audioQuality": quality_label,
            "streamURL": stream_url,
        }));

        state
            .cache_track(CachedTrack {
                id: track_id,
                title: item.title,
                artist: item.artist,
                duration_sec: item.duration_sec,
                video_id: None,
                saavn_encrypted_url: Some(item.encrypted_media_url),
                supports_320: item.supports_320,
                expires_at: expiry,
            })
            .await;
    }

    if let Some(yt_tracks) = yt_res {
        for item in yt_tracks.into_iter().take(15) {
            let track_id = item.id.clone();
            let stream_url = format!("http://{}/api/stream?key={}", host, encode_param(&track_id));

            tracks.push(serde_json::json!({
                "id": track_id,
                "title": item.title,
                "artist": item.artist,
                "album": item.album.unwrap_or_default(),
                "duration": item.duration as f64,
                "artworkURL": item.thumbnail,
                "format": "m4a",
                "audioQuality": "320kbps",
                "streamURL": stream_url,
            }));

            state
                .cache_track(CachedTrack {
                    id: item.id.clone(),
                    title: item.title,
                    artist: item.artist,
                    duration_sec: item.duration,
                    video_id: Some(item.id),
                    saavn_encrypted_url: None,
                    supports_320: false,
                    expires_at: expiry,
                })
                .await;
        }
    }

    if !tracks.is_empty() {
        let mut sc = state.search_cache.write().await;
        if sc.len() > 256 {
            let now = Instant::now();
            sc.retain(|_, v| v.expires_at > now);
        }
        sc.insert(
            cache_key,
            CachedSearchEntry {
                tracks: tracks.clone(),
                expires_at: Instant::now() + SEARCH_CACHE_TTL,
            },
        );
    }

    Json(serde_json::json!({ "tracks": tracks }))
}

async fn resolve_for_id(
    state: &AppState,
    id: &str,
    fallback_title: &str,
    fallback_artist: &str,
) -> Option<ResolvedStream> {
    if let Some(cached) = state.resolver.get_cached(id).await {
        return Some(cached);
    }

    let track_meta = state.get_cached_track(id).await;

    if let Some(ref meta) = track_meta {
        if let Some(ref enc_url) = meta.saavn_encrypted_url {
            if let Some(resolved) =
                StreamResolver::build_saavn_stream(enc_url, meta.supports_320)
            {
                state
                    .resolver
                    .put_cached(id.to_string(), resolved.clone())
                    .await;
                return Some(resolved);
            }
        }
    }

    let title = track_meta
        .as_ref()
        .map(|m| m.title.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_title.trim());

    let artist = track_meta
        .as_ref()
        .map(|m| m.artist.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_artist.trim());

    let video_id = track_meta
        .as_ref()
        .and_then(|m| m.video_id.as_deref())
        .or_else(|| {
            if is_youtube_video_id(id) {
                Some(id)
            } else {
                None
            }
        });

    state
        .resolver
        .resolve_fastest_stream(id, title, artist, video_id)
        .await
}

async fn stream_metadata_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<StreamMetaQuery>,
) -> Response {
    let host = extract_host(&headers, &state);

    match resolve_for_id(&state, &id, &query.title, &query.artist).await {
        Some(resolved) => {
            info!(
                id = %id,
                source = ?resolved.source,
                format = %resolved.format,
                quality = %resolved.quality,
                "Resolved stream for BitChord"
            );

            // Start downloading audio into RAM immediately so BitChord's upcoming HEAD / Range requests hit RAM!
            let _ = state
                .stream_cache
                .get_or_start(&id, &resolved.url, &resolved.mime_type)
                .await;

            let proxy_url = format!("http://{}/api/stream?key={}", host, encode_param(&id));
            let body = serde_json::json!({
                "url": proxy_url,
                "format": resolved.format,
                "codec": resolved.codec,
                "mimeType": resolved.mime_type,
                "quality": resolved.quality,
                "bitrate": resolved.bitrate_bps as f64,
                "sampleRate": resolved.sample_rate_hz as f64,
            });
            (StatusCode::OK, Json(body)).into_response()
        }
        None => {
            warn!(id = %id, "Failed to resolve stream for BitChord track");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "Could not resolve audio stream for this track"
                })),
            )
                .into_response()
        }
    }
}

async fn proxy_stream_handler(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<ProxyStreamQuery>,
) -> Response {
    if let Some(ref direct_url) = query.url {
        if direct_url.starts_with("http://") || direct_url.starts_with("https://") {
            return proxy_upstream_stream(&state.http_client, direct_url, &method, &headers, None)
                .await;
        }
    }

    let lookup_id = query
        .key
        .as_deref()
        .or(query.id.as_deref())
        .unwrap_or("")
        .trim();

    if !lookup_id.is_empty() {
        let title = query.title.as_deref().unwrap_or("");
        let artist = query.artist.as_deref().unwrap_or("");
        if let Some(resolved) = resolve_for_id(&state, lookup_id, title, artist).await {
            let buf = state
                .stream_cache
                .get_or_start(lookup_id, &resolved.url, &resolved.mime_type)
                .await;
            if let Some(buffered_res) = try_serve_from_buffer(&buf, &method, &headers).await {
                return buffered_res;
            }
            return proxy_upstream_stream(
                &state.http_client,
                &resolved.url,
                &method,
                &headers,
                Some(&resolved.mime_type),
            )
            .await;
        }
    } else if let Some(title) = query.title.as_deref().filter(|t| !t.trim().is_empty()) {
        let artist = query.artist.as_deref().unwrap_or("");
        let cache_key = format!("ad_hoc:{}:::{}", title.trim(), artist.trim());
        if let Some(resolved) = state
            .resolver
            .resolve_fastest_stream(&cache_key, title, artist, None)
            .await
        {
            let buf = state
                .stream_cache
                .get_or_start(&cache_key, &resolved.url, &resolved.mime_type)
                .await;
            if let Some(buffered_res) = try_serve_from_buffer(&buf, &method, &headers).await {
                return buffered_res;
            }
            return proxy_upstream_stream(
                &state.http_client,
                &resolved.url,
                &method,
                &headers,
                Some(&resolved.mime_type),
            )
            .await;
        }
    }

    (StatusCode::NOT_FOUND, "Could not resolve audio stream").into_response()
}

pub async fn proxy_upstream_stream(
    http_client: &Client,
    upstream_url: &str,
    method: &Method,
    client_headers: &HeaderMap,
    fallback_mime: Option<&str>,
) -> Response {
    let is_head = *method == Method::HEAD;

    let mut req = http_client
        .request(if is_head { Method::HEAD } else { Method::GET }, upstream_url)
        .header(header::USER_AGENT, BROWSER_UA)
        .header(header::ACCEPT, "audio/*,*/*")
        .header(header::ACCEPT_ENCODING, "identity");

    if let Some(range_val) = client_headers.get(header::RANGE) {
        req = req.header(header::RANGE, range_val.clone());
    }
    if let Some(if_range) = client_headers.get(header::IF_RANGE) {
        req = req.header(header::IF_RANGE, if_range.clone());
    }

    let mut upstream_res = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to upstream audio: {}", err),
            )
                .into_response();
        }
    };

    if is_head && upstream_res.status() == StatusCode::METHOD_NOT_ALLOWED {
        let mut fallback_req = http_client
            .get(upstream_url)
            .header(header::USER_AGENT, BROWSER_UA)
            .header(header::ACCEPT, "audio/*,*/*")
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(range_val) = client_headers.get(header::RANGE) {
            fallback_req = fallback_req.header(header::RANGE, range_val.clone());
        }
        if let Ok(r) = fallback_req.send().await {
            upstream_res = r;
        }
    }

    let status = StatusCode::from_u16(upstream_res.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut res_headers = HeaderMap::new();

    res_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    res_headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    res_headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Content-Type, Accept-Ranges"),
    );
    res_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );

    if let Some(ct) = upstream_res.headers().get(header::CONTENT_TYPE) {
        res_headers.insert(header::CONTENT_TYPE, ct.clone());
    } else if let Some(mime) = fallback_mime {
        if let Ok(hv) = HeaderValue::from_str(mime) {
            res_headers.insert(header::CONTENT_TYPE, hv);
        }
    } else {
        res_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4"));
    }

    if let Some(cl) = upstream_res.headers().get(header::CONTENT_LENGTH) {
        res_headers.insert(header::CONTENT_LENGTH, cl.clone());
    }
    if let Some(cr) = upstream_res.headers().get(header::CONTENT_RANGE) {
        res_headers.insert(header::CONTENT_RANGE, cr.clone());
    }

    if is_head {
        return (status, res_headers, Body::empty()).into_response();
    }

    let stream = upstream_res
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let body = Body::from_stream(stream);

    (status, res_headers, body).into_response()
}
