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
        "http://127.0.0.1:59876/api/stream?key=saavn%3Atest123&quality=HIGH"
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
                .header(header::ORIGIN, "http://127.0.0.1:59876")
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
        "http://127.0.0.1:59876"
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
        "http://127.0.0.1:59876/api/stream?key=saavn%3Ats1&quality=HIGH"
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
        "http://100.107.75.84:59876/api/stream?key=saavn%3Ats1&quality=HIGH"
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
        "http://mybox.tailnet.ts.net:59876/api/stream?key=saavn%3Ats1&quality=HIGH"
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

#[test]
fn test_plugin_settings_roundtrip_and_migration() {
    use aftertone_plugin::settings::{
        load_settings_from_dir, save_settings_to_dir, PluginSettings, UpdateMode,
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("aftertone-settings-test-{}", stamp));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Missing files -> defaults
    let def = load_settings_from_dir(&dir);
    assert!(!def.tailscale_enabled);
    assert_eq!(def.app_update_mode, UpdateMode::NotifyOnly);
    assert_eq!(def.ytdlp_update_mode, UpdateMode::NotifyOnly);

    // 2. Legacy tailscale.enabled migrates
    std::fs::write(dir.join("tailscale.enabled"), b"1\n").unwrap();
    let migrated = load_settings_from_dir(&dir);
    assert!(migrated.tailscale_enabled);
    assert_eq!(migrated.app_update_mode, UpdateMode::NotifyOnly);
    assert_eq!(migrated.ytdlp_update_mode, UpdateMode::NotifyOnly);

    // 3. Roundtrip save/load writes aftertone-plugin.json (never settings.json)
    let custom = PluginSettings {
        tailscale_enabled: true,
        app_update_mode: UpdateMode::AutoUpdate,
        ytdlp_update_mode: UpdateMode::AutoUpdate,
    };
    save_settings_to_dir(&dir, &custom).unwrap();
    assert!(dir.join("aftertone-plugin.json").exists());
    assert!(!dir.join("settings.json").exists());
    assert!(!dir.join("aftertone-plugin.json.tmp").exists());
    let reloaded = load_settings_from_dir(&dir);
    assert!(reloaded.tailscale_enabled);
    assert_eq!(reloaded.app_update_mode, UpdateMode::AutoUpdate);
    assert_eq!(reloaded.ytdlp_update_mode, UpdateMode::AutoUpdate);

    // 4. Corrupt JSON falls back cleanly to defaults
    std::fs::write(dir.join("aftertone-plugin.json"), b"{not valid json").unwrap();
    let corrupt = load_settings_from_dir(&dir);
    assert!(!corrupt.tailscale_enabled);
    assert_eq!(corrupt.app_update_mode, UpdateMode::NotifyOnly);
    assert_eq!(corrupt.ytdlp_update_mode, UpdateMode::NotifyOnly);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_host_validation_and_middleware_rejection() {
    use aftertone_plugin::network::is_allowed_host_value;

    assert!(is_allowed_host_value("127.0.0.1:59876", None, None));
    assert!(is_allowed_host_value("localhost:59876", None, None));
    assert!(is_allowed_host_value("[::1]:59876", None, None));
    assert!(is_allowed_host_value(
        "100.107.75.84:59876",
        Some("100.107.75.84"),
        None
    ));
    assert!(is_allowed_host_value(
        "mybox.tailnet.ts.net:59876",
        None,
        None
    ));
    assert!(is_allowed_host_value(
        "192.168.1.5:59876",
        None,
        Some("0.0.0.0")
    ));

    assert!(!is_allowed_host_value("evil.com:59876", None, None));
    assert!(!is_allowed_host_value(
        "127.0.0.1.evil.com:59876",
        None,
        None
    ));
    assert!(!is_allowed_host_value(
        "100.64.0.1.evil.com:59876",
        None,
        None
    ));
    assert!(!is_allowed_host_value("192.168.1.5:59876", None, None));
    assert!(!is_allowed_host_value("evilts.net:59876", None, None));

    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);

    let ok_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "127.0.0.1:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);

    let bad_res = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "evil.com:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_cors_origin_policy() {
    use aftertone_plugin::network::is_allowed_cors_origin;

    for allowed in [
        "null",
        "http://127.0.0.1:3000",
        "http://localhost:5173",
        "http://[::1]:59876",
        "http://100.107.75.84:59876",
        "http://mybox.ts.net:59876",
        "file://",
        "app://bitchord",
        "https://tauri.localhost",
        "http://app.tauri.localhost",
        "capacitor://localhost",
        "tauri://localhost",
        "bitchord://app",
    ] {
        assert!(
            is_allowed_cors_origin(allowed),
            "expected allowed: {allowed}"
        );
    }

    for denied in [
        "https://evil.example",
        "http://127.0.0.1.evil.example",
        "http://192.168.1.10:3000",
        "https://evilts.net",
    ] {
        assert!(!is_allowed_cors_origin(denied), "expected denied: {denied}");
    }

    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);

    let ok_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manifest.json")
                .header(header::ORIGIN, "http://127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(ok_res
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

    let bad_res = app
        .oneshot(
            Request::builder()
                .uri("/manifest.json")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!bad_res
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
}

#[tokio::test]
async fn test_upstream_url_ssrf_guard_and_redirect_policy() {
    use aftertone_plugin::server::{
        is_allowed_upstream_audio_url, validate_redirect_url, youtube_search_placeholder_metadata,
    };

    for allowed in [
        "https://aac.saavncdn.com/foo.mp4",
        "https://rr1---sn.googlevideo.com/videoplayback",
        "https://www.jiosaavn.com/x",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "https://i.ytimg.com/vi/x.jpg",
    ] {
        assert!(
            is_allowed_upstream_audio_url(allowed),
            "expected allowed: {allowed}"
        );
    }

    for denied in [
        "http://aac.saavncdn.com/foo.mp4",
        "https://127.0.0.1/foo",
        "https://169.254.169.254/latest/meta-data",
        "https://10.0.0.1/x",
        "https://100.64.0.1/x",
        "https://evil.example/a.mp4",
        "https://saavncdn.com.evil.example/a.mp4",
        "https://evilsaavncdn.com/a.mp4",
    ] {
        assert!(
            !is_allowed_upstream_audio_url(denied),
            "expected denied: {denied}"
        );
    }

    assert!(!validate_redirect_url(
        &url::Url::parse("http://127.0.0.1/secret").unwrap()
    ));
    assert!(!validate_redirect_url(
        &url::Url::parse("http://169.254.169.254/latest/meta-data").unwrap()
    ));
    assert!(validate_redirect_url(
        &url::Url::parse("https://aac.saavncdn.com/ok.mp4").unwrap()
    ));

    let (yt_fmt, yt_qual) = youtube_search_placeholder_metadata();
    assert_eq!(yt_fmt, "m4a");
    assert_eq!(yt_qual, "128kbps");
    assert_ne!(yt_qual, "320kbps");

    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);
    let ssrf_res = app
        .oneshot(
            Request::builder()
                .uri("/api/stream?url=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ssrf_res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_stream_cache_limits_and_eviction() {
    use aftertone_plugin::audio::stream_cache::{AudioStreamCache, CacheLimits};

    let def = CacheLimits::default();
    assert_eq!(def.max_tracks, 3);
    assert_eq!(def.max_buffer_bytes, 24 * 1024 * 1024);
    assert_eq!(def.max_total_bytes, 64 * 1024 * 1024);

    let payload = vec![0x42u8; 1200];
    let payload_for_route = payload.clone();
    let mock = Router::new().route(
        "/track.mp4",
        get(move || {
            let data = payload_for_route.clone();
            async move {
                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "audio/mp4".to_string()),
                        (header::CONTENT_LENGTH, data.len().to_string()),
                    ],
                    Body::from(data),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });

    let limits = CacheLimits {
        max_tracks: 2,
        max_buffer_bytes: 1500,
        max_total_bytes: 2048,
    };
    let cache = std::sync::Arc::new(AudioStreamCache::with_limits(
        reqwest::Client::new(),
        limits,
    ));
    let url = format!("http://{addr}/track.mp4");

    let b1 = cache.get_or_start("k1", &url, "audio/mp4").await;
    let mut rx1 = b1.subscribe();
    let _ = rx1.wait_for(|s| s.complete || s.failed).await;
    assert_eq!(cache.cached_count().await, 1);
    assert_eq!(cache.tracked_order_len().await, 1);

    // Adding k2 (1200 bytes) pushes total bytes to 2400 > 2048 -> k1 must be evicted.
    let b2 = cache.get_or_start("k2", &url, "audio/mp4").await;
    let mut rx2 = b2.subscribe();
    let _ = rx2.wait_for(|s| s.complete || s.failed).await;
    assert_eq!(cache.cached_count().await, 1);
    assert_eq!(cache.tracked_order_len().await, 1);

    // Explicit remove clears both entries and order.
    cache.remove("k2").await;
    assert_eq!(cache.cached_count().await, 0);
    assert_eq!(cache.tracked_order_len().await, 0);
}

#[tokio::test]
async fn test_audio_quality_parsing_and_saavn_selection() {
    use aftertone_plugin::audio::stream_resolver::AudioQuality;

    assert_eq!(AudioQuality::parse("HIGH"), AudioQuality::High);
    assert_eq!(AudioQuality::parse("320kbps"), AudioQuality::High);
    assert_eq!(AudioQuality::parse("320"), AudioQuality::High);
    assert_eq!(AudioQuality::parse("medium"), AudioQuality::Medium);
    assert_eq!(AudioQuality::parse("160"), AudioQuality::Medium);
    assert_eq!(AudioQuality::parse("160kbps"), AudioQuality::Medium);
    assert_eq!(AudioQuality::parse("LOW"), AudioQuality::Low);
    assert_eq!(AudioQuality::parse("96"), AudioQuality::Low);
    assert_eq!(AudioQuality::parse("96kbps"), AudioQuality::Low);
    assert_eq!(AudioQuality::parse(""), AudioQuality::High);
    assert_eq!(AudioQuality::parse("invalid"), AudioQuality::High);

    assert_eq!(AudioQuality::High.target_saavn_kbps(true), 320);
    assert_eq!(AudioQuality::High.target_saavn_kbps(false), 160);
    assert_eq!(AudioQuality::Medium.target_saavn_kbps(true), 160);
    assert_eq!(AudioQuality::Medium.target_saavn_kbps(false), 160);
    assert_eq!(AudioQuality::Low.target_saavn_kbps(true), 96);
    assert_eq!(AudioQuality::Low.target_saavn_kbps(false), 96);

    assert_eq!(AudioQuality::High.yt_dlp_format(), "140/251/ba/bestaudio");
    assert_eq!(AudioQuality::Medium.yt_dlp_format(), "140/251/ba/bestaudio");
    assert_eq!(
        AudioQuality::Low.yt_dlp_format(),
        "249/250/139/140/ba/bestaudio"
    );

    // /manifest.json exposes HIGH, MEDIUM, LOW
    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);
    let m_res = app
        .oneshot(
            Request::builder()
                .uri("/manifest.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let m_body = m_res.into_body().collect().await.unwrap().to_bytes();
    let manifest: serde_json::Value = serde_json::from_slice(&m_body).unwrap();
    let opts = manifest["settings"][0]["options"].as_array().unwrap();
    let values: Vec<&str> = opts.iter().filter_map(|o| o["value"].as_str()).collect();
    assert_eq!(values, vec!["HIGH", "MEDIUM", "LOW"]);
}

#[tokio::test]
async fn test_stream_metadata_includes_quality_and_isolates_cache() {
    let state = AppState::new("127.0.0.1:59876".to_string());
    state
        .resolver
        .put_cached(
            "saavn:q1:LOW".to_string(),
            aftertone_plugin::audio::ResolvedStream {
                url: "https://aac.saavncdn.com/q1_96.mp4".to_string(),
                source: StreamSource::JioSaavn,
                format: "m4a".to_string(),
                codec: "aac".to_string(),
                mime_type: "audio/mp4".to_string(),
                quality: "96kbps".to_string(),
                bitrate_bps: 96_000,
                sample_rate_hz: 44_100,
            },
        )
        .await;
    state
        .resolver
        .put_cached(
            "saavn:q1:HIGH".to_string(),
            aftertone_plugin::audio::ResolvedStream {
                url: "https://aac.saavncdn.com/q1_320.mp4".to_string(),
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

    let low_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Aq1?quality=LOW")
                .header(header::HOST, "127.0.0.1:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let low_json: serde_json::Value =
        serde_json::from_slice(&low_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        low_json["url"],
        "http://127.0.0.1:59876/api/stream?key=saavn%3Aq1&quality=LOW"
    );
    assert_eq!(low_json["quality"], "96kbps");

    let high_res = app
        .oneshot(
            Request::builder()
                .uri("/stream/saavn%3Aq1?quality=HIGH")
                .header(header::HOST, "127.0.0.1:59876")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let high_json: serde_json::Value =
        serde_json::from_slice(&high_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        high_json["url"],
        "http://127.0.0.1:59876/api/stream?key=saavn%3Aq1&quality=HIGH"
    );
    assert_eq!(high_json["quality"], "320kbps");
}

#[test]
fn test_semver_tag_comparison() {
    use aftertone_plugin::updater::{is_newer_version, parse_semver_tag};

    assert_eq!(parse_semver_tag("v1.1.0"), Some((1, 1, 0)));
    assert_eq!(parse_semver_tag("V2.0.1"), Some((2, 0, 1)));
    assert_eq!(parse_semver_tag("1.2.3-beta"), Some((1, 2, 3)));
    assert_eq!(parse_semver_tag("main"), None);
    assert_eq!(parse_semver_tag("v1.2"), None);

    assert!(is_newer_version("1.1.0", "v1.2.0"));
    assert!(is_newer_version("1.1.0", "v1.1.1"));
    assert!(is_newer_version("1.1.0", "v2.0.0"));
    assert!(!is_newer_version("1.1.0", "v1.1.0"));
    assert!(!is_newer_version("1.1.0", "v1.0.9"));
    assert!(!is_newer_version("1.1.0", "main"));
}

#[test]
fn test_ytdlp_version_staleness() {
    use aftertone_plugin::updater::{is_ytdlp_stale, parse_ytdlp_version_date};

    assert_eq!(
        parse_ytdlp_version_date("2026.11.01\r\n"),
        Some((2026, 11, 1))
    );
    assert_eq!(parse_ytdlp_version_date("2026.08.19"), Some((2026, 8, 19)));
    assert_eq!(parse_ytdlp_version_date("bad-output"), None);

    assert!(is_ytdlp_stale((2026, 11, 1), (2026, 12, 20), 30));
    assert!(!is_ytdlp_stale((2026, 12, 1), (2026, 12, 20), 30));
    assert!(!is_ytdlp_stale((2026, 11, 20), (2026, 12, 20), 30));
    assert!(is_ytdlp_stale((2026, 11, 19), (2026, 12, 20), 30));
}

#[tokio::test]
async fn test_app_state_tailscale_host_update_and_activity() {
    let state = AppState::new("127.0.0.1:59876".to_string());
    assert_eq!(state.last_activity_secs(), 0);
    state.touch_activity();
    assert!(state.last_activity_secs() > 0);

    let app = build_router(state.clone());

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let j1: serde_json::Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(j1["tailscale"], false);
    assert!(j1["tailscale_host"].is_null());

    state
        .set_tailscale_host(Some("100.107.75.84:59876".to_string()))
        .await;
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let j2: serde_json::Value =
        serde_json::from_slice(&r2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(j2["tailscale"], true);
    assert_eq!(j2["tailscale_host"], "100.107.75.84:59876");

    state.set_tailscale_host(None).await;
    let r3 = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let j3: serde_json::Value =
        serde_json::from_slice(&r3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(j3["tailscale"], false);
}

#[test]
fn test_review_fix_ssrf_ipv6_literals_blocked() {
    use aftertone_plugin::server::{is_allowed_upstream_audio_url, validate_redirect_url};

    for denied in [
        "https://8.8.8.8/audio.mp4",
        "https://[::ffff:127.0.0.1]/secret",
        "https://[::ffff:169.254.169.254]/latest/meta-data",
        "https://[::ffff:10.0.0.1]/x",
        "https://[::ffff:100.64.0.1]/x",
        "https://[fe80::1]/x",
        "https://[fd00::1]/x",
    ] {
        assert!(
            !is_allowed_upstream_audio_url(denied),
            "expected IP literal denied: {denied}"
        );
        assert!(
            !validate_redirect_url(&url::Url::parse(denied).unwrap()),
            "expected redirect IP literal denied: {denied}"
        );
    }
}

#[tokio::test]
async fn test_review_fix_cancel_wakes_waiting_reader() {
    use aftertone_plugin::audio::stream_cache::{try_serve_from_buffer, AudioStreamCache};

    // Mock server that accepts connection and stalls forever without sending headers.
    let stalled = Router::new().route(
        "/stall",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::OK
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, stalled).await;
    });

    let cache = std::sync::Arc::new(AudioStreamCache::new(reqwest::Client::new()));
    let buf = cache
        .get_or_start("stall1", &format!("http://{addr}/stall"), "audio/mp4")
        .await;
    let buf_for_cancel = std::sync::Arc::clone(&buf);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        buf_for_cancel.cancel();
    });

    let headers = HeaderMap::new();
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        try_serve_from_buffer(&buf, &Method::GET, &headers),
    )
    .await
    .expect("reader must wake up on cancel instead of hanging");
    assert!(res.is_none());
}

#[tokio::test]
async fn test_review_fix_host_syntax_non_utf8_and_options_order() {
    use aftertone_plugin::network::is_allowed_host_value;
    use axum::http::HeaderValue;

    for bad in [
        "[::1].evil.com:59876",
        "[::1",
        "127.0.0.1:80@evil.com",
        "127.0.0.1:80/foo",
        "127.0.0.1:99999",
        "127.0.0.1:abc",
    ] {
        assert!(
            !is_allowed_host_value(bad, None, None),
            "expected malformed Host denied: {bad}"
        );
    }

    let state = AppState::new("127.0.0.1:59876".to_string());
    let app = build_router(state);

    // Non-UTF-8 Host header must be rejected with 403.
    let bad_utf8 = HeaderValue::from_bytes(b"\xff\xfe").unwrap();
    let non_utf8_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, bad_utf8)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(non_utf8_res.status(), StatusCode::FORBIDDEN);

    // OPTIONS preflight with allowed Origin but spoofed Host must return 403.
    let preflight_res = app
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/manifest.json")
                .header(header::HOST, "evil.example:59876")
                .header(header::ORIGIN, "http://127.0.0.1:3000")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preflight_res.status(), StatusCode::FORBIDDEN);
}

#[test]
fn test_review_fix_prerelease_not_newer_than_stable() {
    use aftertone_plugin::updater::is_newer_version;

    assert!(!is_newer_version("1.1.0", "v1.2.0-beta.1"));
    assert!(!is_newer_version("1.1.0", "v1.1.0-rc.1"));
    assert!(is_newer_version("1.1.0", "v1.2.0"));
}
