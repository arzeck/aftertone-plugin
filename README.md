# AfterTone BitChord Addon (`aftertone-plugin`)

A high-speed, BitChord-compatible music addon server powered by AfterTone's playback resolution logic (**JioSaavn 320kbps DES-decrypted CDN** + **YouTube InnerTube / `yt-dlp` fallback** + **RAM-buffered HTTP 206 Byte-Range proxy**).

On Windows, `aftertone-plugin.exe` runs silently in the background with **no terminal window**, lives in the **Windows System Tray (hidden app icons)**, supports **Run on Startup**, and automatically routes stream URLs through **Tailscale** when connected.

---

## Features
- **Fast Search & Instant Playback**: JioSaavn-first `/search` with pre-decrypted stream URLs and 5-minute search caching.
- **Zero-Stutter HTTP 206 Range Proxy**: Downloads each active track once in the background into a low-memory LRU RAM buffer (`AudioStreamCache`, default `3 × 24 MiB`, capped at `64 MiB` total via `AFTERTONE_PLUGIN_CACHE_MB`), serving `HEAD` and sequential `Range` requests straight from memory.
- **Audio Quality Selection**: Exposes `HIGH` (320kbps), `MEDIUM` (160kbps), and `LOW` (96kbps data saver) in BitChord's addon settings, threaded end-to-end across `/search`, `/stream/:id`, `/api/stream`, and cache keys.
- **YouTube Fallback**: Concurrently races JioSaavn AAC/M4A against `yt-dlp` YouTube audio, with honest metadata and automatic 30-day staleness checks.
- **Live Dual Local + Tailscale Routing**: Binds to `127.0.0.1:59876` by default for safety. Toggle **Enable Tailscale Access** in the tray menu (or pass `--tailscale` / `AFTERTONE_PLUGIN_TAILSCALE=1`) to listen on **both** `127.0.0.1:59876` and your Tailscale IPv4 (`<tailscale-ip>:59876`) simultaneously without exposing `0.0.0.0` to LAN. Automatically attaches/detaches when Tailscale connects or disconnects after boot — no restart needed.
- **Hardened Local Server**: Validates incoming `Host` headers (`403` on unrecognized hosts), restricts CORS to desktop webviews/loopback/Tailscale (including Electron `Origin: null`), and locks down `/api/stream?url=` with an HTTPS audio-CDN allowlist enforced across redirects.
- **Verified Updates (App + `yt-dlp`)**: Checks GitHub `/releases/latest` out of the box (strictly verifying **SHA-256** against `aftertone-plugin.exe.sha256` or `SHA256SUMS`; pinned `AFTERTONE_PLUGIN_UPDATE_REF` still supported). Both **App** and **`yt-dlp`** updates support **Notify Only** (default) and **Auto-Update** modes in the tray menu, persisted to `aftertone-plugin.json`.
- **Windows System Tray App**:
  - Runs completely in the background (no console window in release builds).
  - Tray menu (left-click or right-click icon in Windows hidden app icons):
    - **Copy Local URL** (`http://127.0.0.1:59876/manifest.json`)
    - **Copy Tailscale URL** (`http://<tailscale-ip>:59876/manifest.json`, shown dynamically whenever Tailscale is enabled and connected)
    - **Enable Tailscale Access** (persisted hot toggle — no restart needed)
    - **Run on Startup** (toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AfterTonePlugin`)
    - **Updates →**
      - **Check for Updates Now** / **Auto-Update App**
      - **Update yt-dlp Now** / **Auto-Update yt-dlp**
    - **Exit**

---

## Requirements
- **Windows 10/11** (for the background tray installer; core server also builds on other platforms with `--no-tray`)
- **[yt-dlp](https://github.com/yt-dlp/yt-dlp)** on `PATH` *(auto-installed by `install.ps1` if missing; needed only for YouTube fallback)*
- **Tailscale** *(optional)* — automatically detected if connected
- **Rust toolchain & MSVC Build Tools** *(only needed when building from source with `-BuildFromSource` or before the first GitHub Release is published)*

---

## Quick Install (Windows)

### One-line `iex` install (downloads pre-built release, no Rust/MSVC needed)
```powershell
irm https://raw.githubusercontent.com/arzeck/aftertone-plugin/main/install.ps1 | iex
```
*(If `irm` times out in PowerShell 5.1, use `curl.exe` instead:)*
```powershell
curl.exe -fsSL https://raw.githubusercontent.com/arzeck/aftertone-plugin/main/install.ps1 | Out-String | iex
```
To pass flags in `iex` mode:
```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/arzeck/aftertone-plugin/main/install.ps1))) -Port 59876 -Startup
```

When a GitHub Release exists, `install.ps1` downloads the pre-built `aftertone-plugin.exe` (~7 MB), verifies its **SHA-256** checksum against `aftertone-plugin.exe.sha256`, installs it to `%APPDATA%\aftertone`, creates a Start Menu shortcut, and launches the background tray app — **no compiler required**.

### Or from a local clone
Run the installer script from PowerShell. It checks requirements, builds the release binary (auto-installing missing **MSVC C++ Build Tools**, **Rust**, and **`yt-dlp`** if needed), installs to `%APPDATA%\aftertone`, creates a Start Menu shortcut, and launches the background tray app:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Optional flags:
- `-Startup` — Automatically enable **Run on Startup** during installation.
- `-Port 59876` — Check/verify on a custom port.
- `-Ref <tag|commit-sha>` — Pin to a specific release tag (e.g. `v1.2.0`) or commit SHA.
- `-Sha256 <hex>` — Optional expected SHA-256 hex digest override for release verification.
- `-BuildFromSource` — Skip pre-built GitHub Releases and compile from source.
- `-Uninstall` — Stop the running app, remove the startup entry, shortcut, and `%APPDATA%\aftertone`.

### Publishing a Pre-built Release (Maintainers)
Push a version tag (`v*`) — GitHub Actions ([.github/workflows/release.yml](.github/workflows/release.yml)) automatically runs `cargo test --locked`, builds `aftertone-plugin.exe` on `windows-latest`, generates `aftertone-plugin.exe.sha256` and `commit.txt`, and publishes the GitHub Release (also runnable manually via **Actions → Release → Run workflow**):
```powershell
git tag v1.2.0
git push origin v1.2.0
```

---

## Adding to BitChord
1. Start `aftertone-plugin.exe` (or run `.\install.ps1`).
2. Click the **AfterTone** icon in the Windows system tray (hidden app icons) -> **Copy BitChord Manifest URL**.
   - Local (default): `http://127.0.0.1:59876/manifest.json`
   - Tailscale opt-in (`--tailscale`): `http://<tailscale-ip>:59876/manifest.json`
3. In **BitChord** -> **Settings** -> **Addons**:
   - Paste the `manifest.json` URL and click **Add**.
   - Enable **Play from Addons** and **Direct Source Stream** for fastest playback.

---

## CLI Options (Headless / Custom Port)
```powershell
aftertone-plugin.exe --no-tray --port 59876
```
- `--host <IP>` (or `AFTERTONE_PLUGIN_HOST`) — Override bind/advertised host (default `127.0.0.1`)
- `--tailscale` (or `AFTERTONE_PLUGIN_TAILSCALE=1`) — Opt in to binding on your Tailscale IPv4 address when connected
- `--port <PORT>` (or `AFTERTONE_PLUGIN_PORT`, default `59876`)
- `--no-tray` — Run in headless console mode without the Windows tray icon
- `--no-auto-update` (or `AFTERTONE_PLUGIN_NO_UPDATE=1`) — Suppress all startup update checks (app and `yt-dlp`, even in `NotifyOnly` mode); manual tray clicks still work
- `AFTERTONE_PLUGIN_CACHE_MB` — Override total RAM audio buffer cap in MiB (`16`–`256`, default `64`)
- `AFTERTONE_PLUGIN_REPO` — Override the GitHub repository (default: `arzeck/aftertone-plugin`)
- `AFTERTONE_PLUGIN_UPDATE_REF` — Optional pinned release tag (e.g. `v1.2.0`) or 40-char commit SHA (defaults to `/releases/latest` when unset)
- `AFTERTONE_PLUGIN_UPDATE_SHA256` — Expected 64-char SHA-256 hex digest (required for pinned commit archives; optional override for releases that ship `.sha256` / `SHA256SUMS`)

---

## Endpoints
- `GET /manifest.json` — BitChord addon manifest (`resources: ["search", "stream"]`, `allowDownloads: true`)
- `GET /search?q=...&title=...&artist=...` — Concurrent JioSaavn + InnerTube search with track metadata caching
- `GET /stream/:id` — Resolves stream metadata (`url`, `format`, `codec`, `mimeType`, `quality`, `bitrate`, `sampleRate`) and pre-warms the RAM stream buffer
- `GET|HEAD /api/stream` — HTTP `206 Partial Content` Byte-Range proxy with `Accept-Ranges: bytes` and CORS headers
- `GET /healthz` — Health and Tailscale status check

---

## Contributing & License
Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).
Licensed under the **GNU General Public License v3.0** — see [LICENSE](LICENSE).
