//! Streaming In-Memory Audio Buffer Cache
//! Downloads each resolved audio stream once in the background and serves
//! concurrent HEAD / HTTP 206 Byte-Range requests directly from RAM with zero extra CDN round-trips.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use reqwest::Client;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{watch, Mutex, RwLock};
use tokio::task::JoinHandle;

const DEFAULT_MAX_CACHED_TRACKS: usize = 3;
const DEFAULT_MAX_BUFFER_BYTES: usize = 24 * 1024 * 1024; // 24 MiB cap per track
const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024; // 64 MiB global cap
const SEEK_AHEAD_BYPASS_BYTES: usize = 512 * 1024; // If client requests >512KB ahead of downloaded cursor, bypass to direct range proxy
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    pub max_tracks: usize,
    pub max_buffer_bytes: usize,
    pub max_total_bytes: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_tracks: DEFAULT_MAX_CACHED_TRACKS,
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

impl CacheLimits {
    /// Reads optional `AFTERTONE_PLUGIN_CACHE_MB` (clamped `16..=256`, default `64`).
    pub fn from_env() -> Self {
        let mb = std::env::var("AFTERTONE_PLUGIN_CACHE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(16, 256))
            .unwrap_or(64);
        let max_total_bytes = mb * 1024 * 1024;
        Self {
            max_tracks: DEFAULT_MAX_CACHED_TRACKS,
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES.min(max_total_bytes),
            max_total_bytes,
        }
    }
}

#[derive(Clone)]
pub struct StreamSnapshot {
    pub headers_ready: bool,
    pub len: usize,
    pub total_len: Option<u64>,
    pub content_type: String,
    pub complete: bool,
    pub failed: bool,
}

pub struct SharedStreamBuffer {
    pub url: String,
    data: RwLock<Vec<u8>>,
    state_tx: watch::Sender<StreamSnapshot>,
    cancel_tx: watch::Sender<bool>,
    _task: Mutex<Option<JoinHandle<()>>>,
}

impl SharedStreamBuffer {
    pub fn subscribe(&self) -> watch::Receiver<StreamSnapshot> {
        self.state_tx.subscribe()
    }

    pub fn snapshot(&self) -> StreamSnapshot {
        self.state_tx.borrow().clone()
    }

    pub async fn read_slice(&self, start: usize, end: usize) -> Bytes {
        let guard = self.data.read().await;
        let clamped_end = end.min(guard.len());
        if start >= clamped_end {
            return Bytes::new();
        }
        Bytes::copy_from_slice(&guard[start..clamped_end])
    }

    pub fn cancel(&self) {
        self.state_tx.send_modify(|s| {
            if !s.complete {
                s.failed = true;
            }
        });
        let _ = self.cancel_tx.send(true);
    }
}

impl Drop for SharedStreamBuffer {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}

pub struct AudioStreamCache {
    client: Client,
    limits: CacheLimits,
    entries: Mutex<HashMap<String, Arc<SharedStreamBuffer>>>,
    order: Mutex<VecDeque<String>>,
}

impl AudioStreamCache {
    pub fn new(client: Client) -> Self {
        Self::with_limits(client, CacheLimits::from_env())
    }

    pub fn with_limits(client: Client, limits: CacheLimits) -> Self {
        Self {
            client,
            limits,
            entries: Mutex::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
        }
    }

    pub async fn cached_count(&self) -> usize {
        self.entries.lock().await.len()
    }

    pub async fn tracked_order_len(&self) -> usize {
        self.order.lock().await.len()
    }

    async fn evict_over_budget(&self, protect_key: &str) {
        let mut map = self.entries.lock().await;
        let mut order = self.order.lock().await;

        let mut total_bytes: usize = map.values().map(|b| b.snapshot().len).sum();
        while order.len() > self.limits.max_tracks || total_bytes > self.limits.max_total_bytes {
            let Some(pos) = order.iter().position(|k| k != protect_key) else {
                break;
            };
            let Some(oldest_key) = order.remove(pos) else {
                break;
            };
            if let Some(evicted) = map.remove(&oldest_key) {
                total_bytes = total_bytes.saturating_sub(evicted.snapshot().len);
                evicted.cancel();
            }
        }
    }

    /// Starts (or reuses) a single background download for `key -> upstream_url`.
    pub async fn get_or_start(
        self: &Arc<Self>,
        key: &str,
        upstream_url: &str,
        fallback_mime: &str,
    ) -> Arc<SharedStreamBuffer> {
        {
            let mut map = self.entries.lock().await;
            if let Some(existing) = map.get(key) {
                let snap = existing.snapshot();
                if !snap.failed && existing.url == upstream_url {
                    return Arc::clone(existing);
                }
                existing.cancel();
                map.remove(key);
            }
        }

        let initial = StreamSnapshot {
            headers_ready: false,
            len: 0,
            total_len: None,
            content_type: fallback_mime.to_string(),
            complete: false,
            failed: false,
        };
        let (state_tx, _) = watch::channel(initial);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        let buf = Arc::new(SharedStreamBuffer {
            url: upstream_url.to_string(),
            data: RwLock::new(Vec::with_capacity(256 * 1024)),
            state_tx,
            cancel_tx,
            _task: Mutex::new(None),
        });

        let client = self.client.clone();
        let max_buffer_bytes = self.limits.max_buffer_bytes;
        let url_owned = upstream_url.to_string();
        let mime_owned = fallback_mime.to_string();
        let buf_bg = Arc::clone(&buf);
        let cache_weak = Arc::downgrade(self);
        let key_owned = key.to_string();

        let handle = tokio::spawn(async move {
            let res = tokio::select! {
                _ = cancel_rx.wait_for(|&c| c) => return,
                r = client
                    .get(&url_owned)
                    .header(header::USER_AGENT, BROWSER_UA)
                    .header(header::ACCEPT, "audio/*,*/*")
                    .header(header::ACCEPT_ENCODING, "identity")
                    .send() => r,
            };

            let upstream = match res {
                Ok(r) if r.status().is_success() => r,
                _ => {
                    buf_bg.state_tx.send_modify(|s| {
                        s.headers_ready = true;
                        s.failed = true;
                    });
                    if let Some(c) = cache_weak.upgrade() {
                        c.remove(&key_owned).await;
                    }
                    return;
                }
            };

            let total_len = upstream.content_length();
            let content_type = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .unwrap_or(mime_owned);

            if let Some(total) = total_len {
                if total as usize <= max_buffer_bytes {
                    let mut guard = buf_bg.data.write().await;
                    let extra = (total as usize).saturating_sub(guard.capacity());
                    if extra > 0 {
                        guard.reserve(extra);
                    }
                }
            }

            buf_bg.state_tx.send_modify(|s| {
                s.headers_ready = true;
                s.total_len = total_len;
                s.content_type = content_type;
            });

            let mut stream = upstream.bytes_stream();
            loop {
                let next_chunk = tokio::select! {
                    _ = cancel_rx.wait_for(|&c| c) => return,
                    c = stream.next() => c,
                };

                match next_chunk {
                    Some(Ok(chunk)) => {
                        let new_len = {
                            let mut guard = buf_bg.data.write().await;
                            if guard.len() + chunk.len() > max_buffer_bytes {
                                buf_bg.state_tx.send_modify(|s| s.failed = true);
                                if let Some(c) = cache_weak.upgrade() {
                                    c.remove(&key_owned).await;
                                }
                                return;
                            }
                            guard.extend_from_slice(&chunk);
                            guard.len()
                        };
                        buf_bg.state_tx.send_modify(|s| {
                            s.len = new_len;
                        });
                        if let Some(c) = cache_weak.upgrade() {
                            c.evict_over_budget(&key_owned).await;
                        }
                    }
                    Some(Err(_)) => {
                        buf_bg.state_tx.send_modify(|s| s.failed = true);
                        if let Some(c) = cache_weak.upgrade() {
                            c.remove(&key_owned).await;
                        }
                        return;
                    }
                    None => {
                        let final_len = buf_bg.data.read().await.len();
                        buf_bg.state_tx.send_modify(|s| {
                            s.len = final_len;
                            if s.total_len.is_none() {
                                s.total_len = Some(final_len as u64);
                            }
                            s.complete = true;
                        });
                        return;
                    }
                }
            }
        });

        *buf._task.lock().await = Some(handle);

        {
            let mut map = self.entries.lock().await;
            let mut order = self.order.lock().await;
            if let Some(displaced) = map.insert(key.to_string(), Arc::clone(&buf)) {
                displaced.cancel();
            }
            order.retain(|k| k != key);
            order.push_back(key.to_string());
        }
        self.evict_over_budget(key).await;

        buf
    }

    pub async fn remove(&self, key: &str) {
        let mut map = self.entries.lock().await;
        let mut order = self.order.lock().await;
        order.retain(|k| k != key);
        if let Some(removed) = map.remove(key) {
            removed.cancel();
        }
    }
}

/// Parses an HTTP `Range: bytes=start-end` header against a known `total_len`.
pub fn parse_byte_range(headers: &HeaderMap, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let range_str = headers.get(header::RANGE)?.to_str().ok()?;
    let spec = range_str.strip_prefix("bytes=")?;
    let (start_str, end_str) = spec.split_once('-')?;

    if start_str.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_str.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }

    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = if end_str.trim().is_empty() {
        total_len - 1
    } else {
        end_str.trim().parse::<u64>().ok()?.min(total_len - 1)
    };

    if start <= end && start < total_len {
        Some((start, end))
    } else {
        None
    }
}

/// Serves a `GET` or `HEAD` request from `SharedStreamBuffer`.
/// Returns `None` if the request seeks far ahead of the buffered cursor (so caller can direct-proxy),
/// or if the buffer failed before completing.
pub async fn try_serve_from_buffer(
    buf: &Arc<SharedStreamBuffer>,
    method: &Method,
    client_headers: &HeaderMap,
) -> Option<Response> {
    let mut rx = buf.subscribe();

    // Wait until headers are ready (Content-Length + Content-Type) or download fails.
    let snap = loop {
        let current = rx.borrow().clone();
        if current.failed {
            return None;
        }
        if current.headers_ready {
            break current;
        }
        if rx.changed().await.is_err() {
            return None;
        }
    };

    let has_range = client_headers.contains_key(header::RANGE);
    let mut res_headers = HeaderMap::new();
    res_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    res_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    if let Ok(ct) = HeaderValue::from_str(&snap.content_type) {
        res_headers.insert(header::CONTENT_TYPE, ct);
    }

    let (status, start, end_opt) = if has_range {
        let total = match snap.total_len {
            Some(t) if t > 0 => t,
            _ => {
                // Unknown total length on a Range request: wait or bypass to direct upstream proxy
                return None;
            }
        };

        let Some((s, e)) = parse_byte_range(client_headers, total) else {
            return Some(
                (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{}", total))],
                )
                    .into_response(),
            );
        };

        // If requesting far ahead of what's downloaded so far (e.g. trailing moov atom), bypass to direct proxy
        if !snap.complete && s as usize > snap.len.saturating_add(SEEK_AHEAD_BYPASS_BYTES) {
            return None;
        }

        let len = e - s + 1;
        res_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        if let Ok(cr) = HeaderValue::from_str(&format!("bytes {}-{}/{}", s, e, total)) {
            res_headers.insert(header::CONTENT_RANGE, cr);
        }
        (StatusCode::PARTIAL_CONTENT, s, Some(e))
    } else {
        if let Some(total) = snap.total_len {
            res_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
        }
        (
            StatusCode::OK,
            0,
            snap.total_len.and_then(|t| t.checked_sub(1)),
        )
    };

    if *method == Method::HEAD {
        return Some((status, res_headers, Body::empty()).into_response());
    }

    let buf_reader = Arc::clone(buf);
    let cursor = start as usize;
    let end_exclusive = end_opt.map(|e| (e + 1) as usize);

    let stream = futures_util::stream::unfold(
        (buf_reader, rx, cursor, end_exclusive),
        |(buf_reader, mut rx, mut cursor, end_exclusive)| async move {
            loop {
                if let Some(limit) = end_exclusive {
                    if cursor >= limit {
                        return None;
                    }
                }

                let snap = rx.borrow().clone();
                if snap.len > cursor {
                    let target_end = match end_exclusive {
                        Some(limit) => snap.len.min(limit),
                        None => snap.len,
                    };
                    let bytes = buf_reader.read_slice(cursor, target_end).await;
                    if !bytes.is_empty() {
                        cursor += bytes.len();
                        return Some((
                            Ok::<Bytes, std::io::Error>(bytes),
                            (buf_reader, rx, cursor, end_exclusive),
                        ));
                    }
                }

                if snap.complete {
                    return None;
                }
                if snap.failed {
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "upstream stream failed",
                        )),
                        (buf_reader, rx, cursor, end_exclusive),
                    ));
                }

                if rx.changed().await.is_err() {
                    return None;
                }
            }
        },
    );

    let body = Body::from_stream(stream);
    Some((status, res_headers, body).into_response())
}
