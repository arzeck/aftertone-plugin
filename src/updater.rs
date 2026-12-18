//! Background GitHub Self-Updater
//! Checks GitHub for new commits on the target branch, builds the updated release binary
//! silently in the background, swaps the running executable, and signals a clean restart.

use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::Client;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

pub const DEFAULT_REPO: &str = "arzeck/aftertone-plugin";
pub const DEFAULT_BRANCH: &str = "main";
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
    Skipped {
        reason: String,
    },
    Failed {
        error: String,
    },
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

#[derive(Clone)]
pub struct UpdateConfig {
    pub repo: String,
    pub branch: String,
    pub enabled: bool,
}

impl UpdateConfig {
    pub fn from_env(disabled_by_flag: bool) -> Self {
        let repo = std::env::var("AFTERTONE_PLUGIN_REPO")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_REPO.to_string());

        let branch = std::env::var("AFTERTONE_PLUGIN_BRANCH")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_BRANCH.to_string());

        let env_disabled = std::env::var("AFTERTONE_PLUGIN_NO_UPDATE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        Self {
            repo,
            branch,
            enabled: !disabled_by_flag && !env_disabled,
        }
    }
}

/// Validates a Git commit SHA (7..=40 ASCII hex characters).
pub fn is_valid_sha(s: &str) -> bool {
    let t = s.trim();
    (7..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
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

/// Parses GitHub's `/repos/{owner}/{repo}/commits/{branch}` JSON payload.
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

/// Checks if a CLI tool exists and succeeds when invoked with `--version`.
async fn tool_available(name: &str) -> bool {
    let mut cmd = Command::new(name);
    cmd.arg("--version");
    configure_no_window(&mut cmd);
    matches!(cmd.output().await, Ok(out) if out.status.success())
}

/// Builds a hidden HTTP client for GitHub API & archive downloads.
fn github_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .build()
        .unwrap_or_default()
}

/// Fetches the latest commit SHA and headline message on `repo`/`branch`.
async fn fetch_latest_commit(client: &Client, repo: &str, branch: &str) -> Result<(String, String), String> {
    let url = format!("https://api.github.com/repos/{}/commits/{}", repo, branch);
    let res = client
        .get(&url)
        .header(USER_AGENT, format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")))
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub check failed: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("GitHub API returned HTTP {}", res.status()));
    }

    let body = res
        .text()
        .await
        .map_err(|e| format!("Failed reading GitHub response: {}", e))?;

    parse_commit_response(&body).ok_or_else(|| "Could not parse GitHub commit response".to_string())
}

/// Uses GitHub's compare API to avoid downgrading unpushed local commits.
async fn compare_commits(
    client: &Client,
    repo: &str,
    local_sha: &str,
    branch: &str,
) -> Option<CompareDecision> {
    if !is_valid_sha(local_sha) {
        return None;
    }
    let url = format!(
        "https://api.github.com/repos/{}/compare/{}...{}",
        repo, local_sha, branch
    );
    let res = client
        .get(&url)
        .header(USER_AGENT, format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")))
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body = res.text().await.ok()?;
    parse_compare_status(&body)
}

async fn fetch_source_via_git(repo: &str, branch: &str, src_dir: &Path) -> Result<(), String> {
    let repo_url = format!("https://github.com/{}.git", repo);

    if src_dir.join(".git").is_dir() {
        let mut fetch = Command::new("git");
        fetch.args(["-C", &src_dir.to_string_lossy(), "fetch", "--depth", "1", "origin", branch]);
        configure_no_window(&mut fetch);
        let status = fetch
            .output()
            .await
            .map_err(|e| format!("git fetch failed: {}", e))?;
        if status.status.success() {
            let mut reset = Command::new("git");
            reset.args(["-C", &src_dir.to_string_lossy(), "reset", "--hard", "FETCH_HEAD"]);
            configure_no_window(&mut reset);
            let reset_out = reset
                .output()
                .await
                .map_err(|e| format!("git reset failed: {}", e))?;
            if reset_out.status.success() {
                return Ok(());
            }
        }
    }

    if src_dir.exists() {
        let _ = std::fs::remove_dir_all(src_dir);
    }
    if let Some(parent) = src_dir.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating update directory: {}", e))?;
    }

    let mut clone = Command::new("git");
    clone.args([
        "clone",
        "--depth",
        "1",
        "--branch",
        branch,
        &repo_url,
        &src_dir.to_string_lossy(),
    ]);
    configure_no_window(&mut clone);
    let out = clone
        .output()
        .await
        .map_err(|e| format!("git clone failed: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git clone exited with error: {}", err.trim()));
    }
    Ok(())
}

async fn fetch_source_via_zip(
    client: &Client,
    repo: &str,
    remote_sha: &str,
    src_dir: &Path,
) -> Result<(), String> {
    let zip_url = format!("https://github.com/{}/archive/{}.zip", repo, remote_sha);
    let res = client
        .get(&zip_url)
        .header(USER_AGENT, format!("aftertone-plugin/{}", env!("CARGO_PKG_VERSION")))
        .send()
        .await
        .map_err(|e| format!("Failed downloading update zip: {}", e))?;
    if !res.status().is_success() {
        return Err(format!("Update zip download returned HTTP {}", res.status()));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|e| format!("Failed reading update zip: {}", e))?;

    let parent = src_dir
        .parent()
        .ok_or_else(|| "Invalid update source directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating update directory: {}", e))?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let zip_path = parent.join(format!("update-{}.zip", stamp));
    let extract_dir = parent.join(format!("extract-{}", stamp));

    std::fs::write(&zip_path, &bytes)
        .map_err(|e| format!("Failed saving update zip: {}", e))?;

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
        cmd.output().await.map(|o| o.status.success()).unwrap_or(false)
    };
    #[cfg(not(windows))]
    let extract_ok = {
        let mut cmd = Command::new("unzip");
        cmd.args(["-q", "-o", &zip_path.to_string_lossy(), "-d", &extract_dir.to_string_lossy()]);
        cmd.output().await.map(|o| o.status.success()).unwrap_or(false)
    };

    let _ = std::fs::remove_file(&zip_path);
    if !extract_ok {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err("Failed extracting update zip archive".to_string());
    }

    let extracted_root = std::fs::read_dir(&extract_dir)
        .map_err(|e| format!("Failed reading extracted archive: {}", e))?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .ok_or_else(|| "Extracted archive contained no directory".to_string())?;

    if src_dir.exists() {
        let _ = std::fs::remove_dir_all(src_dir);
    }
    std::fs::rename(&extracted_root, src_dir)
        .map_err(|e| format!("Failed moving extracted source: {}", e))?;
    let _ = std::fs::remove_dir_all(&extract_dir);
    Ok(())
}

async fn build_and_swap(
    client: &Client,
    repo: &str,
    branch: &str,
    remote_sha: &str,
) -> Result<(), String> {
    if !tool_available("cargo").await {
        return Err("Rust/Cargo not found on PATH (cannot self-build update)".to_string());
    }

    let cache_root = update_cache_root();
    let src_dir = cache_root.join("src");
    let target_dir = cache_root.join("target");
    std::fs::create_dir_all(&cache_root)
        .map_err(|e| format!("Failed creating update cache dir: {}", e))?;

    if tool_available("git").await {
        if let Err(_git_err) = fetch_source_via_git(repo, branch, &src_dir).await {
            fetch_source_via_zip(client, repo, remote_sha, &src_dir).await?;
        }
    } else {
        fetch_source_via_zip(client, repo, remote_sha, &src_dir).await?;
    }

    let mut build_cmd = Command::new("cargo");
    build_cmd
        .args(["build", "--release"])
        .current_dir(&src_dir)
        .env("AFTERTONE_BUILD_COMMIT", remote_sha)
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
    if !built_exe.is_file() {
        return Err(format!("Built binary missing at {}", built_exe.display()));
    }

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

    if let Err(copy_err) = std::fs::copy(&built_exe, &current_exe) {
        let _ = std::fs::rename(&backup_path, &current_exe);
        return Err(format!("Failed installing updated exe: {}", copy_err));
    }

    let _ = std::fs::write(exe_dir.join(COMMIT_FILE_NAME), format!("{}\n", remote_sha));

    let icon_src = src_dir.join("assets").join("aftertone.ico");
    let icon_dst = exe_dir.join("aftertone.ico");
    if icon_src.is_file() && icon_dst.exists() {
        let _ = std::fs::copy(&icon_src, &icon_dst);
    }

    Ok(())
}

/// Checks GitHub for new commits and installs them in the background when available.
/// Returns `UpdateOutcome::Updated` once the new binary is swapped into place on disk.
pub async fn check_and_apply_update<F>(
    config: &UpdateConfig,
    in_flight: &Arc<AtomicBool>,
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

    let (remote_sha, message) = match fetch_latest_commit(&client, &config.repo, &config.branch).await {
        Ok(res) => res,
        Err(error) => return UpdateOutcome::Failed { error },
    };

    if is_valid_sha(&local_sha) && local_sha.eq_ignore_ascii_case(&remote_sha) {
        return UpdateOutcome::UpToDate { sha: local_sha };
    }

    if is_valid_sha(&local_sha) {
        match compare_commits(&client, &config.repo, &local_sha, &config.branch).await {
            Some(CompareDecision::UpToDate) => {
                return UpdateOutcome::UpToDate { sha: local_sha };
            }
            Some(CompareDecision::LocalAhead) => {
                return UpdateOutcome::LocalAhead {
                    local_sha,
                    remote_sha,
                };
            }
            Some(CompareDecision::Diverged) => {
                return UpdateOutcome::Skipped {
                    reason: format!(
                        "Local commit {} diverged from {}",
                        short_sha(&local_sha),
                        config.branch
                    ),
                };
            }
            Some(CompareDecision::UpdateAvailable { .. }) | None => {}
        }
    }

    let summary = if message.is_empty() {
        format!("Installing commit {} in background...", short_sha(&remote_sha))
    } else {
        format!(
            "Installing {} ({}) in background...",
            short_sha(&remote_sha),
            message
        )
    };
    notify("Update Available", &summary);

    match build_and_swap(&client, &config.repo, &config.branch, &remote_sha).await {
        Ok(()) => UpdateOutcome::Updated {
            from_sha: local_sha,
            to_sha: remote_sha,
            message,
        },
        Err(error) => UpdateOutcome::Failed { error },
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
