use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tower::ServiceExt;

use aftertone_plugin::audio::des_cipher::decrypt_saavn_media_url;
use aftertone_plugin::audio::stream_resolver::{
    build_validated_youtube_url, is_allowed_youtube_url, is_youtube_video_id, StreamSource,
};
use aftertone_plugin::audio::StreamResolver;
use aftertone_plugin::network::{
    is_loopback_host, is_tailscale_cgnat, parse_tailscale_status_json,
};
use aftertone_plugin::server::{build_router, AppState, CachedTrack};
use aftertone_plugin::tray::{format_startup_command, select_best_ico_image};
use aftertone_plugin::updater::{
    is_valid_sha, parse_checksum_file, parse_commit_response, parse_compare_status, sha256_hex,
    short_sha, verify_sha256, CompareDecision,
};

#[test]
fn test_des_decrypt_edge_cases() {
    assert_eq!(decrypt_saavn_media_url(""), "");
    assert_eq!(decrypt_saavn_media_url("   "), "");
    assert_eq!(decrypt_saavn_media_url("not_valid_base64!"), "");
    assert_eq!(decrypt_saavn_media_url("AAAA"), ""); // not a multiple of 8 bytes
}

#[test]
fn test_youtube_video_id_validation() {
    assert!(is_youtube_video_id("kJQP7kiw5Fk"));
    assert!(is_youtube_video_id("dQw4w9WgXcQ"));
    assert!(!is_youtube_video_id("saavn:12345"));
    assert!(!is_youtube_video_id("short"));
    assert!(!is_youtube_video_id("too_long_video_id"));
    assert!(!is_youtube_video_id("--exec=calc"));

    assert_eq!(
        build_validated_youtube_url("dQw4w9WgXcQ").as_deref(),
        Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
    );
    assert!(build_validated_youtube_url("--exec=calc").is_none());
    assert!(is_allowed_youtube_url(
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
    ));
    assert!(is_allowed_youtube_url(
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    ));
    assert!(!is_allowed_youtube_url(
        "http://www.youtube.com/watch?v=dQw4w9WgXcQ"
    ));
    assert!(!is_allowed_youtube_url(
        "https://evil.example/watch?v=dQw4w9WgXcQ"
    ));
}

#[test]
fn test_youtube_stream_metadata_inference() {
    let opus = StreamResolver::build_youtube_stream(
        "https://rr1---sn.googlevideo.com/videoplayback?itag=251&mime=audio%2Fwebm".to_string(),
    );
    assert_eq!(opus.source, StreamSource::YouTube);
    assert_eq!(opus.format, "opus");
    assert_eq!(opus.codec, "opus");
    assert_eq!(opus.mime_type, "audio/webm");
    assert_eq!(opus.sample_rate_hz, 48_000);

    let aac = StreamResolver::build_youtube_stream(
        "https://rr1---sn.googlevideo.com/videoplayback?itag=140&mime=audio%2Fmp4".to_string(),
    );
    assert_eq!(aac.source, StreamSource::YouTube);
    assert_eq!(aac.format, "m4a");
    assert_eq!(aac.codec, "aac");
    assert_eq!(aac.mime_type, "audio/mp4");
    assert_eq!(aac.sample_rate_hz, 44_100);
}

#[tokio::test]
async fn test_manifest_and_healthz() {
    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);

    let res = app
        .oneshot(
            Request::builder()
                .uri("/manifest.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let manifest: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(manifest["id"], "aftertone-plugin");
    assert_eq!(manifest["allowDownloads"], true);
    assert_eq!(manifest["bitchordAuth"], false);
    assert!(manifest["resources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "search"));
    assert!(manifest["resources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "stream"));
}

#[tokio::test]
async fn test_empty_search_returns_empty_tracks() {
    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);

    let res = app
        .oneshot(
            Request::builder()
                .uri("/search?q=")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["tracks"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_stream_metadata_cached_and_not_found() {
    let state = AppState::new("127.0.0.1:59876".to_string());
    state
        .resolver
        .put_cached(
            "saavn:test123".to_string(),
            aftertone_plugin::audio::ResolvedStream {
                url: "https://aac.saavncdn.com/mock_320.mp4".to_string(),
                source: StreamSource::JioSaavn,
                format: "m4a".to_string(),
                codec: "aac".to_string(),
                mime_type: "audio/mp4".to_string(),
                quality: "320kbps".to_string(),
                bitrate_bps: 320_000,
                sample_rate_hz: 44_100,
            },
        )
        .await;

    let app = build_router(state);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Atest123")
                .header(header::HOST, "127.0.0.1:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["url"],
        "http://127.0.0.1:59876/api/stream?key=saavn%3Atest123"
    );
    assert_eq!(json["format"], "m4a");
    assert_eq!(json["codec"], "aac");
    assert_eq!(json["mimeType"], "audio/mp4");
    assert_eq!(json["quality"], "320kbps");
    assert_eq!(json["bitrate"], 320000.0);
    assert_eq!(json["sampleRate"], 44100.0);

    let not_found = app
        .oneshot(
            Request::builder()
                .uri("/stream/missing-id")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_proxy_range_and_head_requests() {
    let payload: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
    let payload_for_get = payload.clone();

    let mock_app = Router::new().route(
        "/audio.mp4",
        get(move |method: Method, headers: HeaderMap| {
            let data = payload_for_get.clone();
            async move {
                if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                    if let Some(spec) = range.strip_prefix("bytes=") {
                        let parts: Vec<&str> = spec.split('-').collect();
                        let start: usize = parts[0].parse().unwrap_or(0);
                        let end: usize = parts
                            .get(1)
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(data.len() - 1)
                            .min(data.len() - 1);
                        let slice = data[start..=end].to_vec();
                        let cr = format!("bytes {}-{}/{}", start, end, data.len());
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                (header::CONTENT_TYPE, "audio/mp4".to_string()),
                                (header::CONTENT_LENGTH, slice.len().to_string()),
                                (header::CONTENT_RANGE, cr),
                                (header::ACCEPT_RANGES, "bytes".to_string()),
                            ],
                            if method == Method::HEAD {
                                Body::empty()
                            } else {
                                Body::from(slice)
                            },
                        )
                            .into_response();
                    }
                }
                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "audio/mp4".to_string()),
                        (header::CONTENT_LENGTH, data.len().to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_string()),
                    ],
                    if method == Method::HEAD {
                        Body::empty()
                    } else {
                        Body::from(data)
                    },
                )
                    .into_response()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let state = AppState::new("127.0.0.1:59876".to_string());
    state
        .cache_track(CachedTrack {
            id: "mock1".to_string(),
            title: "Mock".to_string(),
            artist: "Tester".to_string(),
            duration_sec: 180,
            video_id: None,
            saavn_encrypted_url: None,
            supports_320: true,
            expires_at: Instant::now() + Duration::from_secs(60),
        })
        .await;
    state
        .resolver
        .put_cached(
            "mock1".to_string(),
            aftertone_plugin::audio::ResolvedStream {
                url: format!("http://{}/audio.mp4", mock_addr),
                source: StreamSource::JioSaavn,
                format: "m4a".to_string(),
                codec: "aac".to_string(),
                mime_type: "audio/mp4".to_string(),
                quality: "320kbps".to_string(),
                bitrate_bps: 320_000,
                sample_rate_hz: 44_100,
            },
        )
        .await;

    let app = build_router(state);

    // 1. Range GET
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream?key=mock1")
                .header(header::RANGE, "bytes=10-109")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(res.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(
        res.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 10-109/1024"
    );
    assert_eq!(
        res.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "*"
    );
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), &payload[10..=109]);

    // 2. HEAD request
    let head_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/api/stream?key=mock1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_res.status(), StatusCode::OK);
    assert_eq!(
        head_res.headers().get(header::CONTENT_LENGTH).unwrap(),
        "1024"
    );
    let head_body = head_res.into_body().collect().await.unwrap().to_bytes();
    assert!(head_body.is_empty());

    // 3. Second Range request (served from RAM StreamCache)
    let res2 = app
        .oneshot(
            Request::builder()
                .uri("/api/stream?key=mock1")
                .header(header::RANGE, "bytes=512-1023")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res2.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 512-1023/1024"
    );
    let body2 = res2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body2.as_ref(), &payload[512..=1023]);
}

#[test]
fn test_tailscale_status_parsing_and_helpers() {
    use std::net::Ipv4Addr;

    assert!(is_tailscale_cgnat(&Ipv4Addr::new(100, 107, 75, 84)));
    assert!(is_tailscale_cgnat(&Ipv4Addr::new(100, 64, 0, 1)));
    assert!(!is_tailscale_cgnat(&Ipv4Addr::new(192, 168, 1, 1)));
    assert!(!is_tailscale_cgnat(&Ipv4Addr::new(127, 0, 0, 1)));

    assert!(is_loopback_host("127.0.0.1:59876"));
    assert!(is_loopback_host("localhost:59876"));
    assert!(!is_loopback_host("100.107.75.84:59876"));
    assert!(!is_loopback_host("mybox.tailnet.ts.net:59876"));

    let running_json = r#"{
        "BackendState": "Running",
        "Self": {
            "Online": true,
            "TailscaleIPs": ["100.107.75.84", "fd7a:115c:a1e0::9a37:4b55"]
        }
    }"#;
    assert_eq!(
        parse_tailscale_status_json(running_json).as_deref(),
        Some("100.107.75.84")
    );

    let stopped_json = r#"{
        "BackendState": "Stopped",
        "Self": {
            "Online": false,
            "TailscaleIPs": ["100.107.75.84"]
        }
    }"#;
    assert_eq!(parse_tailscale_status_json(stopped_json), None);

    let offline_json = r#"{
        "BackendState": "Running",
        "Self": {
            "Online": false,
            "TailscaleIPs": ["100.107.75.84"]
        }
    }"#;
    assert_eq!(parse_tailscale_status_json(offline_json), None);
}

#[tokio::test]
async fn test_dual_host_preserves_local_and_tailscale_urls() {
    let state = AppState::new("127.0.0.1:59876".to_string())
        .with_tailscale_host(Some("100.107.75.84:59876".to_string()));
    state
        .resolver
        .put_cached(
            "saavn:ts1".to_string(),
            aftertone_plugin::audio::ResolvedStream {
                url: "https://aac.saavncdn.com/mock_320.mp4".to_string(),
                source: StreamSource::JioSaavn,
                format: "m4a".to_string(),
                codec: "aac".to_string(),
                mime_type: "audio/mp4".to_string(),
                quality: "320kbps".to_string(),
                bitrate_bps: 320_000,
                sample_rate_hz: 44_100,
            },
        )
        .await;

    let app = build_router(state);

    // Loopback requests keep loopback URLs (fast local playback).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Ats1")
                .header(header::HOST, "127.0.0.1:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["url"],
        "http://127.0.0.1:59876/api/stream?key=saavn%3Ats1"
    );

    // Tailscale IP requests keep Tailscale IP URLs.
    let res_ts = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Ats1")
                .header(header::HOST, "100.107.75.84:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_ts.status(), StatusCode::OK);
    let body_ts = res_ts.into_body().collect().await.unwrap().to_bytes();
    let json_ts: serde_json::Value = serde_json::from_slice(&body_ts).unwrap();
    assert_eq!(
        json_ts["url"],
        "http://100.107.75.84:59876/api/stream?key=saavn%3Ats1"
    );

    // Tailscale MagicDNS Host header is preserved.
    let res2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Ats1")
                .header(header::HOST, "mybox.tailnet.ts.net:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let body2 = res2.into_body().collect().await.unwrap().to_bytes();
    let json2: serde_json::Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(
        json2["url"],
        "http://mybox.tailnet.ts.net:59876/api/stream?key=saavn%3Ats1"
    );

    // /healthz exposes both local host and tailscale_host when dual-listening.
    let hz = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hz.status(), StatusCode::OK);
    let hz_body = hz.into_body().collect().await.unwrap().to_bytes();
    let hz_json: serde_json::Value = serde_json::from_slice(&hz_body).unwrap();
    assert_eq!(hz_json["ok"], true);
    assert_eq!(hz_json["host"], "127.0.0.1:59876");
    assert_eq!(hz_json["tailscale"], true);
    assert_eq!(hz_json["tailscale_host"], "100.107.75.84:59876");
}

#[test]
fn test_tray_icon_selection_and_startup_command() {
    let ico = include_bytes!("../assets/aftertone.ico");
    let (slice, w, h) = select_best_ico_image(ico).expect("valid embedded ico");
    assert!(!slice.is_empty());
    assert!(w >= 16 && h >= 16);
    assert!(select_best_ico_image(&[]).is_none());

    let cmd = format_startup_command(std::path::Path::new(
        r"C:\Users\Test\AppData\Roaming\aftertone\aftertone-plugin.exe",
    ));
    assert_eq!(
        cmd,
        r#""C:\Users\Test\AppData\Roaming\aftertone\aftertone-plugin.exe""#
    );
}

#[test]
fn test_updater_sha_and_github_parsers() {
    assert!(is_valid_sha("30487a5"));
    assert!(is_valid_sha("30487a5123456789abcdef0123456789abcdef01"));
    assert!(!is_valid_sha("unknown"));
    assert!(!is_valid_sha("12345"));
    assert!(!is_valid_sha("zzzzzzz"));
    assert_eq!(
        short_sha("30487a5123456789abcdef0123456789abcdef01"),
        "30487a5"
    );
    assert_eq!(short_sha("abc"), "abc");

    let commit_json = r#"{
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "commit": {
            "message": "feat: add auto-updater\n\nMore details here"
        }
    }"#;
    assert_eq!(
        parse_commit_response(commit_json),
        Some((
            "0123456789abcdef0123456789abcdef01234567".to_string(),
            "feat: add auto-updater".to_string()
        ))
    );
    assert!(parse_commit_response(r#"{"sha":"not-a-sha"}"#).is_none());

    assert_eq!(
        parse_compare_status(r#"{"status":"identical","ahead_by":0}"#),
        Some(CompareDecision::UpToDate)
    );
    assert_eq!(
        parse_compare_status(r#"{"status":"ahead","ahead_by":3}"#),
        Some(CompareDecision::UpdateAvailable { ahead_by: 3 })
    );
    assert_eq!(
        parse_compare_status(r#"{"status":"behind","ahead_by":0}"#),
        Some(CompareDecision::LocalAhead)
    );
    assert_eq!(
        parse_compare_status(r#"{"status":"diverged","ahead_by":2}"#),
        Some(CompareDecision::Diverged)
    );
    assert_eq!(parse_compare_status(r#"{"status":"unknown"}"#), None);

    // NIST FIPS 180-4 SHA-256 test vectors
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(verify_sha256(
        b"abc",
        "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
    ));
    assert!(!verify_sha256(
        b"abd",
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    ));

    let sums =
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad *aftertone-plugin.exe\n";
    assert_eq!(
        parse_checksum_file(sums, "aftertone-plugin.exe").as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert_eq!(
        parse_checksum_file(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "aftertone-plugin.exe"
        )
        .as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert!(parse_checksum_file(sums, "other.exe").is_none());
}
