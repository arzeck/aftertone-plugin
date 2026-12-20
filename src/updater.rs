//! Pinned, Checksum-Verified GitHub Self-Updater
//! Never clones or executes code from a mutable branch. Requires a pinned release tag or commit SHA
//! plus SHA-256 checksum verification before extracting, building, or replacing the running binary.

use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::Client;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

use crate::logging;
use crate::settings::{exe_dir, UpdateMode};

pub const DEFAULT_REPO: &str = "arzeck/aftertone-plugin";
pub const BUILD_COMMIT: &str = env!("AFTERTONE_BUILD_COMMIT");
pub const COMMIT_FILE_NAME: &str = "commit.txt";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareDecision {
    UpToDate,
    UpdateAvailable { ahead_by: u64 },
    LocalAhead,
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    UpToDate {
        sha: String,
    },
    LocalAhead {
        local_sha: String,
        remote_sha: String,
    },
    Updated {
        from_sha: String,
        to_sha: String,
        message: String,
    },
    UpdateAvailableNotified {
        version: String,
    },
    Skipped {
        reason: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YtDlpUpdateOutcome {
    UpToDate { version: String },
    OutdatedNotified { version: String },
    Updated { output: String },
    ExternallyManaged { message: String },
    NotInstalled,
    Failed { error: String },
}

#[derive(Debug, Deserialize)]
struct GithubCommitResponse {
    sha: Option<String>,
    commit: Option<GithubCommitDetail>,
}

#[derive(Debug, Deserialize)]
struct GithubCommitDetail {
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubCompareResponse {
    status: Option<String>,
    ahead_by: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: Option<String>,
    target_commitish: Option<String>,
    prerelease: Option<bool>,
    draft: Option<bool>,
    assets: Option<Vec<GithubReleaseAsset>>,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Clone)]
pub struct UpdateConfig {
    pub repo: String,
    pub pinned_ref: Option<String>,
    pub expected_sha256: Option<String>,
    pub enabled: bool,
    pub mode: UpdateMode,
}

impl UpdateConfig {
    pub fn from_env(disabled_by_flag: bool) -> Self {
        Self::from_env_with_mode(disabled_by_flag, UpdateMode::NotifyOnly)
    }

    pub fn from_env_with_mode(disabled_by_flag: bool, mode: UpdateMode) -> Self {
        let repo = std::env::var("AFTERTONE_PLUGIN_REPO")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_REPO.to_string());

        let pinned_ref = std::env::var("AFTERTONE_PLUGIN_UPDATE_REF")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let expected_sha256 = std::env::var("AFTERTONE_PLUGIN_UPDATE_SHA256")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| is_valid_sha256(s));

        let env_disabled = std::env::var("AFTERTONE_PLUGIN_NO_UPDATE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        Self {
            repo,
            pinned_ref,
            expected_sha256,
            enabled: !disabled_by_flag && !env_disabled,
            mode,
        }
    }
}

/// Parses a `vX.Y.Z` or `X.Y.Z` (with optional `-prerelease`) tag into `(major, minor, patch)`.
pub fn parse_semver_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = stripped.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns true only when `candidate_tag` is a stable release strictly newer than `current`.
pub fn is_newer_version(current: &str, candidate_tag: &str) -> bool {
    let cand_trimmed = candidate_tag.trim();
    let cand_stripped = cand_trimmed
        .strip_prefix('v')
        .or_else(|| cand_trimmed.strip_prefix('V'))
        .unwrap_or(cand_trimmed);
    if cand_stripped.contains('-') {
        return false;
    }
    match (parse_semver_tag(current), parse_semver_tag(candidate_tag)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Parses `yt-dlp --version` output (`YYYY.MM.DD`) into `(year, month, day)`.
pub fn parse_ytdlp_version_date(raw: &str) -> Option<(i32, u32, u32)> {
    let line = raw.lines().next()?.trim();
    let mut parts = line.split('.');
    let y = parts.next()?.parse::<i32>().ok()?;
    let m = parts.next()?.parse::<u32>().ok()?;
    let d = parts.next()?.parse::<u32>().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(2000..=2200).contains(&y) {
        return None;
    }
    Some((y, m, d))
}

/// Howard Hinnant's `days_from_civil` formula (zero dependencies).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Converts a Unix timestamp (seconds) into UTC `(year, month, day)`.
pub fn civil_from_unix_secs(secs: u64) -> (i32, u32, u32) {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Returns true when `version_date` is strictly older than `today_utc` by more than `max_age_days`.
pub fn is_ytdlp_stale(
    version_date: (i32, u32, u32),
    today_utc: (i32, u32, u32),
    max_age_days: i64,
) -> bool {
    let age = days_from_civil(today_utc.0, today_utc.1, today_utc.2)
        - days_from_civil(version_date.0, version_date.1, version_date.2);
    age > max_age_days
}

/// Validates a Git commit SHA (7..=40 ASCII hex characters).
pub fn is_valid_sha(s: &str) -> bool {
    let t = s.trim();
    (7..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates a full 40-character commit SHA.
pub fn is_full_commit_sha(s: &str) -> bool {
    let t = s.trim();
    t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates a SHA-256 hex digest (64 ASCII hex characters).
pub fn is_valid_sha256(s: &str) -> bool {
    let t = s.trim();
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns a short 7-character commit SHA for display.
pub fn short_sha(sha: &str) -> &str {
    let t = sha.trim();
    if t.len() >= 7 {
        &t[..7]
    } else {
        t
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase 64-char hex.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:08x}", word);
    }
    out
}

/// Verifies that `data`'s SHA-256 matches `expected_hex` using constant-time byte comparison.
pub fn verify_sha256(data: &[u8], expected_hex: &str) -> bool {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if !is_valid_sha256(&expected) {
        return false;
    }
    let actual = sha256_hex(data);
    let mut diff: u8 = 0;
    for (a, b) in actual.bytes().zip(expected.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Extracts a SHA-256 hex digest from a `.sha256` or `SHA256SUMS` file.
pub fn parse_checksum_file(contents: &str, target_filename: &str) -> Option<String> {
    let target_lower = target_filename.trim().to_ascii_lowercase();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?.to_ascii_lowercase();
        if !is_valid_sha256(&hash) {
            continue;
        }
        match parts.next() {
            None => return Some(hash),
            Some(file) => {
                let normalized = file.trim_start_matches('*').to_ascii_lowercase();
                if normalized == target_lower {
                    return Some(hash);
                }
            }
        }
    }
    None
}

/// Parses GitHub's `/repos/{owner}/{repo}/commits/{ref}` JSON payload.
pub fn parse_commit_response(raw: &str) -> Option<(String, String)> {
    let parsed: GithubCommitResponse = serde_json::from_str(raw).ok()?;
    let sha = parsed.sha?.trim().to_string();
    if !is_valid_sha(&sha) {
        return None;
    }
    let message = parsed
        .commit
        .and_then(|c| c.message)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Some((sha, message))
}

/// Parses GitHub's `/repos/{owner}/{repo}/compare/{base}...{head}` JSON payload.
pub fn parse_compare_status(raw: &str) -> Option<CompareDecision> {
    let parsed: GithubCompareResponse = serde_json::from_str(raw).ok()?;
    let status = parsed.status?.trim().to_ascii_lowercase();
    match status.as_str() {
        "identical" => Some(CompareDecision::UpToDate),
        "ahead" => {
            let ahead_by = parsed.ahead_by.unwrap_or(1);
            if ahead_by > 0 {
                Some(CompareDecision::UpdateAvailable { ahead_by })
            } else {
                Some(CompareDecision::UpToDate)
            }
        }
        "behind" => Some(CompareDecision::LocalAhead),
        "diverged" => Some(CompareDecision::Diverged),
        _ => None,
    }
}

/// Returns the currently running commit SHA by checking `commit.txt` beside the exe, then build-time env.
pub fn current_commit() -> String {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let commit_file = dir.join(COMMIT_FILE_NAME);
            if let Ok(contents) = std::fs::read_to_string(commit_file) {
                let trimmed = contents.trim();
                if is_valid_sha(trimmed) {
                    return trimmed.to_string();
                }
            }
        }
    }
    if is_valid_sha(BUILD_COMMIT) {
        BUILD_COMMIT.to_string()
    } else {
        "unknown".to_string()
    }
}

/// Removes leftover `*.old` executable backups from previous self-updates.
pub fn cleanup_old_binaries() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe_path.parent() else {
        return;
    };
    let Some(exe_name) = exe_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{}.", exe_name);

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&prefix) && name_str.ends_with(".old") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn configure_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

fn update_cache_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            if !local_app_data.trim().is_empty() {
                return PathBuf::from(local_app_data).join("aftertone-update");
            }
        }
    }
    std::env::temp_dir().join("aftertone-plugin-update")
}

async fn tool_available(name: &str) -> bool {
    let mut cmd = Command::new(name);
    cmd.arg("--version");
    configure_no_window(&mut cmd);
    matches!(cmd.output().await, Ok(out) if out.status.success())
}

fn github_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .build()
        .unwrap_or_default()
}

fn replace_current_exe(new_exe_bytes: &[u8], commit_or_tag: &str) -> Result<(), String> {
    let exe_name = if cfg!(windows) {
        "aftertone-plugin.exe"
    } else {
        "aftertone-plugin"
    };
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current exe: {}", e))?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "Current exe has no parent directory".to_string())?;

    let backup_path = {
        let standard = exe_dir.join(format!("{}.old", exe_name));
        if standard.exists() && std::fs::remove_file(&standard).is_err() {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            exe_dir.join(format!("{}.{}.old", exe_name, stamp))
        } else {
            standard
        }
    };

    std::fs::rename(&current_exe, &backup_path)
        .map_err(|e| format!("Cannot move current exe aside: {}", e))?;

    if let Err(write_err) = std::fs::write(&current_exe, new_exe_bytes) {
        let _ = std::fs::rename(&backup_path, &current_exe);
        return Err(format!("Failed writing updated exe: {}", write_err));
    }

    if is_valid_sha(commit_or_tag) {
        let _ = std::fs::write(
            exe_dir.join(COMMIT_FILE_NAME),
            format!("{}\n", commit_or_tag),
        );
    }

    Ok(())
}

async fn apply_pinned_commit_zip(
    client: &Client,
    repo: &str,
    pinned_sha: &str,
    expected_sha256: &str,
) -> Result<(), String> {
    if !tool_available("cargo").await {
        return Err("Rust/Cargo not found on PATH (cannot build pinned commit)".to_string());
    }

    let zip_url = format!("https://github.com/{}/archive/{}.zip", repo, pinned_sha);
    let res = client
        .get(&zip_url)
        .header(
            USER_AGENT,
            format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await
        .map_err(|e| format!("Failed downloading pinned archive: {}", e))?;
    if !res.status().is_success() {
        return Err(format!(
            "Pinned archive download returned HTTP {}",
            res.status()
        ));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|e| format!("Failed reading pinned archive: {}", e))?;

    // Mandatory integrity check BEFORE extracting or running cargo build.
    if !verify_sha256(&bytes, expected_sha256) {
        return Err("SHA-256 verification failed for downloaded commit archive".to_string());
    }

    let cache_root = update_cache_root();
    let src_dir = cache_root.join("src");
    let target_dir = cache_root.join("target");
    std::fs::create_dir_all(&cache_root)
        .map_err(|e| format!("Failed creating update cache dir: {}", e))?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let zip_path = cache_root.join(format!("update-{}.zip", stamp));
    let extract_dir = cache_root.join(format!("extract-{}", stamp));

    std::fs::write(&zip_path, &bytes).map_err(|e| format!("Failed saving update zip: {}", e))?;

    #[cfg(windows)]
    let extract_ok = {
        let ps_cmd = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            zip_path.display().to_string().replace('\'', "''"),
            extract_dir.display().to_string().replace('\'', "''")
        );
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd]);
        configure_no_window(&mut cmd);
        cmd.output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    #[cfg(not(windows))]
    let extract_ok = {
        let mut cmd = Command::new("unzip");
        cmd.args([
            "-q",
            "-o",
            &zip_path.to_string_lossy(),
            "-d",
            &extract_dir.to_string_lossy(),
        ]);
        cmd.output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    };

    let _ = std::fs::remove_file(&zip_path);
    if !extract_ok {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err("Failed extracting verified update archive".to_string());
    }

    let extracted_root = std::fs::read_dir(&extract_dir)
        .map_err(|e| format!("Failed reading extracted archive: {}", e))?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .ok_or_else(|| "Extracted archive contained no directory".to_string())?;

    if src_dir.exists() {
        let _ = std::fs::remove_dir_all(&src_dir);
    }
    std::fs::rename(&extracted_root, &src_dir)
        .map_err(|e| format!("Failed moving extracted source: {}", e))?;
    let _ = std::fs::remove_dir_all(&extract_dir);

    let mut build_cmd = Command::new("cargo");
    build_cmd
        .args(["build", "--release"])
        .current_dir(&src_dir)
        .env("AFTERTONE_BUILD_COMMIT", pinned_sha)
        .env("CARGO_TARGET_DIR", &target_dir);
    configure_no_window(&mut build_cmd);

    let build_out = build_cmd
        .output()
        .await
        .map_err(|e| format!("cargo build failed to start: {}", e))?;
    if !build_out.status.success() {
        let stderr = String::from_utf8_lossy(&build_out.stderr);
        let tail = stderr
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!("Build failed: {}", tail));
    }

    let exe_name = if cfg!(windows) {
        "aftertone-plugin.exe"
    } else {
        "aftertone-plugin"
    };
    let built_exe = target_dir.join("release").join(exe_name);
    let new_bytes =
        std::fs::read(&built_exe).map_err(|e| format!("Failed reading built binary: {}", e))?;

    replace_current_exe(&new_bytes, pinned_sha)
}

async fn fetch_latest_release(
    client: &Client,
    repo: &str,
) -> Result<GithubReleaseResponse, String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let res = client
        .get(&url)
        .header(
            USER_AGENT,
            format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")),
        )
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Failed checking latest release: {}", e))?;
    if !res.status().is_success() {
        return Err(format!(
            "Latest release lookup returned HTTP {}",
            res.status()
        ));
    }
    res.json()
        .await
        .map_err(|e| format!("Invalid latest release JSON: {}", e))
}

async fn apply_release_metadata(
    client: &Client,
    release: GithubReleaseResponse,
    tag_label: &str,
    expected_sha256_override: Option<&str>,
) -> Result<String, String> {
    let assets = release.assets.unwrap_or_default();
    let exe_name = if cfg!(windows) {
        "aftertone-plugin.exe"
    } else {
        "aftertone-plugin"
    };

    let bin_asset = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(exe_name))
        .ok_or_else(|| format!("Release '{}' is missing {} asset", tag_label, exe_name))?;

    let checksum_hex = match expected_sha256_override {
        Some(h) if is_valid_sha256(h) => h.to_ascii_lowercase(),
        _ => {
            let sum_asset = assets
                .iter()
                .find(|a| {
                    let n = a.name.to_ascii_lowercase();
                    n == format!("{}.sha256", exe_name.to_ascii_lowercase()) || n == "sha256sums"
                })
                .ok_or_else(|| {
                    format!(
                        "Release '{}' is missing a SHA-256 checksum asset ({}.sha256 or SHA256SUMS)",
                        tag_label, exe_name
                    )
                })?;

            let sum_text = client
                .get(&sum_asset.browser_download_url)
                .header(
                    USER_AGENT,
                    format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")),
                )
                .send()
                .await
                .map_err(|e| format!("Failed downloading checksum asset: {}", e))?
                .error_for_status()
                .map_err(|e| format!("Checksum asset HTTP error: {}", e))?
                .text()
                .await
                .map_err(|e| format!("Failed reading checksum asset: {}", e))?;

            parse_checksum_file(&sum_text, exe_name).ok_or_else(|| {
                format!("No valid SHA-256 entry for {} in checksum file", exe_name)
            })?
        }
    };

    let bin_bytes = client
        .get(&bin_asset.browser_download_url)
        .header(
            USER_AGENT,
            format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await
        .map_err(|e| format!("Failed downloading release binary: {}", e))?
        .error_for_status()
        .map_err(|e| format!("Release binary HTTP error: {}", e))?
        .bytes()
        .await
        .map_err(|e| format!("Failed reading release binary: {}", e))?;

    if !verify_sha256(&bin_bytes, &checksum_hex) {
        return Err(format!(
            "SHA-256 verification failed for release '{}' ({})",
            tag_label, exe_name
        ));
    }

    let recorded = release
        .target_commitish
        .filter(|s| is_valid_sha(s))
        .unwrap_or_else(|| release.tag_name.unwrap_or_else(|| tag_label.to_string()));
    replace_current_exe(&bin_bytes, &recorded)?;
    Ok(recorded)
}

async fn apply_pinned_release(
    client: &Client,
    repo: &str,
    tag: &str,
    expected_sha256_override: Option<&str>,
) -> Result<String, String> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/tags/{}",
        repo, tag
    );
    let res = client
        .get(&url)
        .header(
            USER_AGENT,
            format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")),
        )
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Failed querying release '{}': {}", tag, e))?;
    if !res.status().is_success() {
        return Err(format!(
            "Release '{}' lookup returned HTTP {}",
            tag,
            res.status()
        ));
    }

    let release: GithubReleaseResponse = res
        .json()
        .await
        .map_err(|e| format!("Invalid release metadata JSON: {}", e))?;
    apply_release_metadata(client, release, tag, expected_sha256_override).await
}

/// Checks GitHub Releases (latest by default, or pinned `AFTERTONE_PLUGIN_UPDATE_REF`).
/// Always requires SHA-256 verification before replacing the running binary.
/// Never executes code from a mutable branch.
pub async fn check_and_apply_update<F>(
    config: &UpdateConfig,
    in_flight: &Arc<AtomicBool>,
    apply_if_available: bool,
    notify: F,
) -> UpdateOutcome
where
    F: Fn(&str, &str) + Send + Sync,
{
    if !config.enabled {
        return UpdateOutcome::Skipped {
            reason: "Auto-update disabled".to_string(),
        };
    }

    if in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return UpdateOutcome::Skipped {
            reason: "Update check already in progress".to_string(),
        };
    }

    struct ResetGuard(Arc<AtomicBool>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _guard = ResetGuard(Arc::clone(in_flight));

    let local_sha = current_commit();
    let client = github_client();

    let Some(ref pinned_ref) = config.pinned_ref else {
        // Default: check GitHub /releases/latest strictly by semver + SHA-256 asset.
        let release = match fetch_latest_release(&client, &config.repo).await {
            Ok(r) => r,
            Err(error) => {
                logging::log_line("WARN", &error);
                return UpdateOutcome::Failed { error };
            }
        };
        let tag = release.tag_name.clone().unwrap_or_default();
        if release.draft == Some(true)
            || release.prerelease == Some(true)
            || !is_newer_version(env!("CARGO_PKG_VERSION"), &tag)
        {
            return UpdateOutcome::UpToDate {
                sha: if is_valid_sha(&local_sha) {
                    local_sha
                } else {
                    format!("v{}", env!("CARGO_PKG_VERSION"))
                },
            };
        }

        if !apply_if_available {
            let msg = format!(
                "Release {} is available (current v{}). Click 'Check for Updates Now' in tray to install.",
                tag,
                env!("CARGO_PKG_VERSION")
            );
            logging::log_line("INFO", &msg);
            notify("Update Available", &msg);
            return UpdateOutcome::UpdateAvailableNotified { version: tag };
        }

        notify(
            "Verified Update",
            &format!("Downloading release {}...", tag),
        );
        return match apply_release_metadata(
            &client,
            release,
            &tag,
            config.expected_sha256.as_deref(),
        )
        .await
        {
            Ok(recorded) => {
                logging::log_line(
                    "INFO",
                    &format!("Updated to verified release {} ({})", tag, recorded),
                );
                UpdateOutcome::Updated {
                    from_sha: local_sha,
                    to_sha: recorded,
                    message: format!("SHA-256 verified release {}", tag),
                }
            }
            Err(error) => {
                logging::log_line("ERROR", &error);
                UpdateOutcome::Failed { error }
            }
        };
    };

    if is_full_commit_sha(pinned_ref) {
        if is_valid_sha(&local_sha) && local_sha.eq_ignore_ascii_case(pinned_ref) {
            return UpdateOutcome::UpToDate { sha: local_sha };
        }
        let Some(ref expected) = config.expected_sha256 else {
            let reason =
                "Pinned commit update requires AFTERTONE_PLUGIN_UPDATE_SHA256.".to_string();
            logging::log_line("WARN", &reason);
            return UpdateOutcome::Skipped { reason };
        };

        if !apply_if_available {
            let msg = format!(
                "Pinned commit {} is available. Click 'Check for Updates Now' in tray to install.",
                short_sha(pinned_ref)
            );
            notify("Update Available", &msg);
            return UpdateOutcome::UpdateAvailableNotified {
                version: pinned_ref.clone(),
            };
        }

        notify(
            "Verified Update",
            &format!("Downloading pinned commit {}...", short_sha(pinned_ref)),
        );
        return match apply_pinned_commit_zip(&client, &config.repo, pinned_ref, expected).await {
            Ok(()) => {
                logging::log_line("INFO", &format!("Updated to pinned commit {}", pinned_ref));
                UpdateOutcome::Updated {
                    from_sha: local_sha,
                    to_sha: pinned_ref.clone(),
                    message: "SHA-256 verified pinned commit".to_string(),
                }
            }
            Err(error) => {
                logging::log_line("ERROR", &error);
                UpdateOutcome::Failed { error }
            }
        };
    }

    if !apply_if_available {
        notify(
            "Update Available",
            &format!(
                "Pinned release {} configured. Click 'Check for Updates Now' in tray.",
                pinned_ref
            ),
        );
        return UpdateOutcome::UpdateAvailableNotified {
            version: pinned_ref.clone(),
        };
    }

    // Otherwise treat pinned_ref as a GitHub Release tag (must ship SHA-256 checksum).
    notify(
        "Verified Update",
        &format!("Checking pinned release {}...", pinned_ref),
    );
    match apply_pinned_release(
        &client,
        &config.repo,
        pinned_ref,
        config.expected_sha256.as_deref(),
    )
    .await
    {
        Ok(recorded) => {
            logging::log_line(
                "INFO",
                &format!("Updated to verified release {} ({})", pinned_ref, recorded),
            );
            UpdateOutcome::Updated {
                from_sha: local_sha,
                to_sha: recorded,
                message: format!("SHA-256 verified release {}", pinned_ref),
            }
        }
        Err(error) => {
            logging::log_line("ERROR", &error);
            UpdateOutcome::Failed { error }
        }
    }
}

const YTDLP_MAX_AGE_DAYS: i64 = 30;
const YTDLP_AUTO_CHECK_COOLDOWN_SECS: u64 = 24 * 60 * 60;
const YTDLP_STAMP_FILE: &str = "ytdlp-check.stamp";

fn should_run_ytdlp_auto_attempt(now_secs: u64) -> bool {
    let Some(dir) = exe_dir() else {
        return true;
    };
    let stamp_path = dir.join(YTDLP_STAMP_FILE);
    let last = std::fs::read_to_string(stamp_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    now_secs.saturating_sub(last) >= YTDLP_AUTO_CHECK_COOLDOWN_SECS
}

fn record_ytdlp_auto_attempt(now_secs: u64) {
    if let Some(dir) = exe_dir() {
        let _ = std::fs::write(dir.join(YTDLP_STAMP_FILE), format!("{}\n", now_secs));
    }
}

/// Checks `yt-dlp --version` against a 30-day staleness threshold and either notifies or runs `yt-dlp -U`.
/// Never silently invokes `winget upgrade`; externally managed installs report a manual command hint.
pub async fn check_or_update_ytdlp<F>(
    mode: UpdateMode,
    apply_now: bool,
    notify: F,
) -> YtDlpUpdateOutcome
where
    F: Fn(&str, &str) + Send + Sync,
{
    let mut ver_cmd = Command::new("yt-dlp");
    ver_cmd.arg("--version");
    configure_no_window(&mut ver_cmd);

    let ver_out = match ver_cmd.output().await {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return YtDlpUpdateOutcome::NotInstalled,
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let today_utc = civil_from_unix_secs(now_secs);
    let stale = parse_ytdlp_version_date(&ver_out)
        .map(|d| is_ytdlp_stale(d, today_utc, YTDLP_MAX_AGE_DAYS))
        .unwrap_or(false);

    if !apply_now && !stale {
        return YtDlpUpdateOutcome::UpToDate { version: ver_out };
    }

    let should_apply = apply_now || mode == UpdateMode::AutoUpdate;
    if !should_apply {
        let msg = format!(
            "yt-dlp is outdated ({}). Click 'Update yt-dlp Now' in the tray menu.",
            ver_out
        );
        logging::log_line("INFO", &msg);
        notify("yt-dlp Update Available", &msg);
        return YtDlpUpdateOutcome::OutdatedNotified { version: ver_out };
    }

    if !apply_now && !should_run_ytdlp_auto_attempt(now_secs) {
        return YtDlpUpdateOutcome::OutdatedNotified { version: ver_out };
    }
    if !apply_now {
        record_ytdlp_auto_attempt(now_secs);
    }

    logging::log_line("INFO", &format!("Running yt-dlp -U (current {})", ver_out));
    let mut upd_cmd = Command::new("yt-dlp");
    upd_cmd.arg("-U");
    configure_no_window(&mut upd_cmd);

    let output = match upd_cmd.output().await {
        Ok(o) => o,
        Err(e) => {
            let err = format!("Failed to run yt-dlp -U: {}", e);
            logging::log_line("WARN", &err);
            return YtDlpUpdateOutcome::Failed { error: err };
        }
    };

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .trim()
    .to_string();
    let lower = combined.to_ascii_lowercase();

    if lower.contains("package manager")
        || lower.contains("externally managed")
        || lower.contains("winget")
        || lower.contains("auto-update") && lower.contains("disabled")
    {
        let hint =
            "yt-dlp is managed externally. Update it with: winget upgrade --id yt-dlp.yt-dlp"
                .to_string();
        logging::log_line("INFO", &hint);
        notify("yt-dlp Update", &hint);
        return YtDlpUpdateOutcome::ExternallyManaged { message: hint };
    }

    if output.status.success() {
        let summary = combined
            .lines()
            .last()
            .unwrap_or("yt-dlp updated.")
            .to_string();
        logging::log_line("INFO", &format!("yt-dlp update result: {}", summary));
        notify("yt-dlp Updated", &summary);
        YtDlpUpdateOutcome::Updated { output: summary }
    } else {
        let err = if combined.is_empty() {
            format!("yt-dlp -U exited with {}", output.status)
        } else {
            combined
                .lines()
                .last()
                .unwrap_or("yt-dlp -U failed")
                .to_string()
        };
        logging::log_line("WARN", &err);
        notify("yt-dlp Update Failed", &err);
        YtDlpUpdateOutcome::Failed { error: err }
    }
}

/// Spawns the newly installed executable with the caller's original CLI arguments.
pub fn spawn_relaunch(target_exe: &Path) -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cmd = std::process::Command::new(target_exe);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn()?;
    Ok(())
}
