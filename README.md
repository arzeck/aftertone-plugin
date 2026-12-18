# AfterTone BitChord Addon (`aftertone-plugin`)

A high-speed, BitChord-compatible music addon server powered by AfterTone's playback resolution logic (**JioSaavn 320kbps DES-decrypted CDN** + **YouTube InnerTube / `yt-dlp` fallback** + **RAM-buffered HTTP 206 Byte-Range proxy**).

On Windows, `aftertone-plugin.exe` runs silently in the background with **no terminal window**, lives in the **Windows System Tray (hidden app icons)**, supports **Run on Startup**, and automatically routes stream URLs through **Tailscale** when connected.

---

## Features
- **Fast Search & Instant Playback**: JioSaavn-first `/search` with pre-decrypted stream URLs and 5-minute search caching.
- **Zero-Stutter HTTP 206 Range Proxy**: Downloads each active track once in the background into an LRU RAM buffer (`AudioStreamCache`), serving `HEAD` and sequential `Range` requests straight from memory.
- **YouTube Fallback**: Concurrently races JioSaavn 320kbps AAC/M4A against `yt-dlp` YouTube audio (`140`/`251`/`bestaudio`) when needed.
- **Dual Local + Tailscale Routing**: Binds to `127.0.0.1:59876` by default for safety. Toggle **Enable Tailscale Access** in the tray menu (or pass `--tailscale` / `AFTERTONE_PLUGIN_TAILSCALE=1`) to listen on **both** `127.0.0.1:59876` and your Tailscale IPv4 (`<tailscale-ip>:59876`) simultaneously without exposing `0.0.0.0` to LAN.
- **Verified Pinned Updates**: Updates are only applied when pinned to an explicit release tag or 40-char commit SHA (`AFTERTONE_PLUGIN_UPDATE_REF`) with a verified **SHA-256** checksum (`AFTERTONE_PLUGIN_UPDATE_SHA256` or a release `.sha256` / `SHA256SUMS` asset). Mutable branch execution is refused.
- **Windows System Tray App**:
  - Runs completely in the background (no console window in release builds).
  - Tray menu (left-click or right-click icon in Windows hidden app icons):
    - **Copy Local URL** (`http://127.0.0.1:59876/manifest.json`)
    - **Copy Tailscale URL** (`http://<tailscale-ip>:59876/manifest.json`, shown when Tailscale is enabled and connected)
    - **Enable Tailscale Access** (persisted toggle that restarts with Local + Tailscale dual listening)
    - **Check for Updates**
    - **Run on Startup** (toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AfterTonePlugin`)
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
- `-Ref <tag|commit-sha>` — Pin to a specific release tag (e.g. `v1.0.0`) or commit SHA.
- `-Sha256 <hex>` — Optional expected SHA-256 hex digest override for release verification.
- `-BuildFromSource` — Skip pre-built GitHub Releases and compile from source.
- `-Uninstall` — Stop the running app, remove the startup entry, shortcut, and `%APPDATA%\aftertone`.

### Publishing a Pre-built Release (Maintainers)
Push a version tag (`v*`) — GitHub Actions ([.github/workflows/release.yml](.github/workflows/release.yml)) automatically runs `cargo test --locked`, builds `aftertone-plugin.exe` on `windows-latest`, generates `aftertone-plugin.exe.sha256` and `commit.txt`, and publishes the GitHub Release (also runnable manually via **Actions → Release → Run workflow**):
```powershell
git tag v1.0.0
git push origin v1.0.0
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
- `--no-auto-update` (or `AFTERTONE_PLUGIN_NO_UPDATE=1`) — Disable automatic update checks on startup
- `AFTERTONE_PLUGIN_REPO` — Override the GitHub repository (default: `arzeck/aftertone-plugin`)
- `AFTERTONE_PLUGIN_UPDATE_REF` — Pinned release tag (e.g. `v1.0.1`) or 40-char commit SHA required for updates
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
