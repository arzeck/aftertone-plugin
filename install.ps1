<#
.SYNOPSIS
    Checks requirements, builds, and installs AfterTone BitChord Addon into %APPDATA%\aftertone.

.PARAMETER Startup
    Enables "Run on Startup" in HKCU\Software\Microsoft\Windows\CurrentVersion\Run.

.PARAMETER Uninstall
    Stops AfterTone Plugin, removes startup registration, Start Menu shortcut, and %APPDATA%\aftertone.

.PARAMETER SkipBuild
    Installs an existing target\release\aftertone-plugin.exe without running cargo build.
#>
[CmdletBinding()]
param(
    [switch]$Startup,
    [switch]$Uninstall,
    [switch]$SkipBuild,
    [string]$RepoUrl = "https://github.com/arzeck/aftertone-plugin",
    [string]$Branch = "main"
)

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:APPDATA "aftertone"
$ExeName = "aftertone-plugin.exe"
$InstalledExe = Join-Path $InstallDir $ExeName
$RunRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "AfterTonePlugin"
$ShortcutPath = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\AfterTone Plugin.lnk"

function Write-Step([string]$Label, [string]$Status, [string]$Color = "Cyan") {
    Write-Host ("[{0}] {1}" -f $Status, $Label) -ForegroundColor $Color
}

function Stop-AfterTonePlugin {
    $procs = Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue
    if ($procs) {
        Write-Step "Stopping running aftertone-plugin process(es)..." "INFO" "Yellow"
        $procs | Stop-Process -Force
        Start-Sleep -Milliseconds 600
    }
}

if ($Uninstall) {
    Write-Host "`n=== Uninstalling AfterTone Plugin ===" -ForegroundColor Cyan
    Stop-AfterTonePlugin

    if (Test-Path $RunRegPath) {
        $existingRun = Get-ItemProperty -Path $RunRegPath -Name $RunValueName -ErrorAction SilentlyContinue
        if ($existingRun) {
            Remove-ItemProperty -Path $RunRegPath -Name $RunValueName -Force
            Write-Step "Removed Run on Startup registry entry" "PASS" "Green"
        }
    }

    if (Test-Path $ShortcutPath) {
        Remove-Item -Path $ShortcutPath -Force
        Write-Step "Removed Start Menu shortcut" "PASS" "Green"
    }

    if (Test-Path $InstallDir) {
        Remove-Item -Path $InstallDir -Recurse -Force
        Write-Step "Removed $InstallDir" "PASS" "Green"
    } else {
        Write-Step "$InstallDir not found (already removed)" "INFO" "Gray"
    }

    Write-Host "`nUninstall complete." -ForegroundColor Green
    exit 0
}

Write-Host "`n=== AfterTone Plugin Requirement Check ===" -ForegroundColor Cyan

# 1. Windows OS Check
if ($env:OS -ne "Windows_NT") {
    Write-Step "This installer targets Windows (detected OS: $env:OS)." "FAIL" "Red"
    exit 1
}
Write-Step "Operating System: Windows ($env:PROCESSOR_ARCHITECTURE)" "PASS" "Green"

# 2. Resolve source directory (supports both local .\install.ps1 and `irm ... | iex`)
$SourceDir = $PSScriptRoot
$TempCloneDir = $null
$IsLocalRepo = (-not [string]::IsNullOrWhiteSpace($SourceDir)) -and (Test-Path (Join-Path $SourceDir "Cargo.toml"))

if (-not $IsLocalRepo) {
    $TempCloneDir = Join-Path $env:TEMP ("aftertone-plugin-install-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    Write-Step "Remote/iex mode: fetching source from $RepoUrl ($Branch)..." "INFO" "Cyan"
    $gitCmd = Get-Command "git" -ErrorAction SilentlyContinue
    if ($gitCmd) {
        & git clone --depth 1 --branch $Branch "$RepoUrl.git" $TempCloneDir
        if ($LASTEXITCODE -ne 0) {
            Write-Step "git clone failed." "FAIL" "Red"
            exit 1
        }
    } else {
        $zipUrl = "$RepoUrl/archive/refs/heads/$Branch.zip"
        $zipPath = "$TempCloneDir.zip"
        Invoke-WebRequest -Uri $zipUrl -OutFile $zipPath -UseBasicParsing
        Expand-Archive -Path $zipPath -DestinationPath $TempCloneDir -Force
        Remove-Item -Path $zipPath -Force -ErrorAction SilentlyContinue
        $extracted = Get-ChildItem -Path $TempCloneDir -Directory | Select-Object -First 1
        if ($extracted) {
            $TempCloneDir = $extracted.FullName
        }
    }
    $SourceDir = $TempCloneDir
    Write-Step "Source ready at $SourceDir" "PASS" "Green"
}

# 3. Check Rust / Cargo (if building)
$PrebuiltExe = Join-Path $SourceDir "target\release\$ExeName"
$NeedsBuild = (-not $SkipBuild) -or (-not (Test-Path $PrebuiltExe))
$CargoCmd = Get-Command "cargo" -ErrorAction SilentlyContinue
$RustcCmd = Get-Command "rustc" -ErrorAction SilentlyContinue

if ($NeedsBuild) {
    if (-not $CargoCmd -or -not $RustcCmd) {
        Write-Step "Rust toolchain (cargo / rustc) is not installed or not on PATH." "FAIL" "Red"
        Write-Host "Install Rust via: winget install Rustlang.Rustup" -ForegroundColor Yellow
        exit 1
    }
    $rustcVer = (& rustc --version) 2>$null
    Write-Step "Rust toolchain: $rustcVer" "PASS" "Green"
} else {
    Write-Step "Using existing binary: $PrebuiltExe" "PASS" "Green"
}

# 3. Check yt-dlp (required for YouTube fallback)
$YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
if (-not $YtDlpCmd) {
    Write-Step "yt-dlp not found on PATH (needed for YouTube fallback)." "WARN" "Yellow"
    $winget = Get-Command "winget" -ErrorAction SilentlyContinue
    if ($winget) {
        $reply = Read-Host "Install yt-dlp automatically with winget? [Y/n]"
        if ([string]::IsNullOrWhiteSpace($reply) -or $reply -match "^[Yy]") {
            & winget install --id yt-dlp.yt-dlp -e --accept-source-agreements --accept-package-agreements
            $env:Path = [System.Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [System.Environment]::GetEnvironmentVariable("Path", "User")
            $YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
        }
    }
    if (-not $YtDlpCmd) {
        Write-Step "yt-dlp is still missing. JioSaavn 320kbps will work, but YouTube fallback requires yt-dlp on PATH." "WARN" "Yellow"
    }
}
if ($YtDlpCmd) {
    $ytVer = (& yt-dlp --version) 2>$null
    Write-Step "yt-dlp: $ytVer ($($YtDlpCmd.Source))" "PASS" "Green"
}

# 4. Check Tailscale (optional)
$TailscaleIp = $null
$TailscaleCmd = Get-Command "tailscale" -ErrorAction SilentlyContinue
if ($TailscaleCmd) {
    try {
        $tsJson = (& tailscale status --json) 2>$null | ConvertFrom-Json
        if ($tsJson.BackendState -eq "Running" -and $tsJson.Self.Online -ne $false) {
            $TailscaleIp = $tsJson.Self.TailscaleIPs | Where-Object { $_ -match '^100\.' } | Select-Object -First 1
        }
    } catch { }
}
if ($TailscaleIp) {
    Write-Step "Tailscale connected: $TailscaleIp (stream URLs will route through Tailscale)" "PASS" "Green"
} else {
    Write-Step "Tailscale not connected (will use 127.0.0.1)" "INFO" "Gray"
}

# 5. Resolve current commit SHA for auto-updater tracking
$CommitSha = $null
if (Test-Path (Join-Path $SourceDir ".git")) {
    try {
        $sha = (& git -C $SourceDir rev-parse HEAD) 2>$null
        if ($sha -and $sha.Trim() -match '^[0-9a-fA-F]{7,40}$') {
            $CommitSha = $sha.Trim()
        }
    } catch { }
}
if (-not $CommitSha) {
    try {
        $repoSlug = ($RepoUrl -replace '^https?://github\.com/', '') -replace '\.git$', ''
        $commitInfo = Invoke-RestMethod -Uri "https://api.github.com/repos/$repoSlug/commits/$Branch" -Headers @{ "User-Agent" = "aftertone-plugin-installer" } -TimeoutSec 10
        if ($commitInfo.sha -and $commitInfo.sha -match '^[0-9a-fA-F]{7,40}$') {
            $CommitSha = $commitInfo.sha
        }
    } catch { }
}
if ($CommitSha) {
    Write-Step "Tracking commit: $($CommitSha.Substring(0, 7))" "INFO" "Gray"
}

# 6. Build Release Binary
if ($NeedsBuild) {
    Write-Host "`n=== Building Release Binary ===" -ForegroundColor Cyan
    Push-Location $SourceDir
    try {
        Stop-AfterTonePlugin
        if ($CommitSha) {
            $env:AFTERTONE_BUILD_COMMIT = $CommitSha
        }
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            Write-Step "cargo build --release failed." "FAIL" "Red"
            exit $LASTEXITCODE
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $PrebuiltExe)) {
    Write-Step "Release binary not found at $PrebuiltExe" "FAIL" "Red"
    exit 1
}

# 7. Install to %APPDATA%\aftertone
Write-Host "`n=== Installing to $InstallDir ===" -ForegroundColor Cyan
Stop-AfterTonePlugin

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Path $PrebuiltExe -Destination $InstalledExe -Force

if ($CommitSha) {
    Set-Content -Path (Join-Path $InstallDir "commit.txt") -Value $CommitSha -NoNewline
}

foreach ($extra in @("README.md", "LICENSE")) {
    $src = Join-Path $SourceDir $extra
    if (Test-Path $src) {
        Copy-Item -Path $src -Destination (Join-Path $InstallDir $extra) -Force
    }
}
$iconSrc = Join-Path $SourceDir "assets\aftertone.ico"
$InstalledIcon = Join-Path $InstallDir "aftertone.ico"
if (Test-Path $iconSrc) {
    Copy-Item -Path $iconSrc -Destination $InstalledIcon -Force
}
Write-Step "Installed $InstalledExe" "PASS" "Green"

# 7. Start Menu Shortcut
try {
    $wsh = New-Object -ComObject WScript.Shell
    $sc = $wsh.CreateShortcut($ShortcutPath)
    $sc.TargetPath = $InstalledExe
    $sc.WorkingDirectory = $InstallDir
    $sc.Description = "AfterTone BitChord Addon"
    if (Test-Path $InstalledIcon) {
        $sc.IconLocation = "$InstalledIcon,0"
    }
    $sc.Save()
    Write-Step "Created Start Menu shortcut: $ShortcutPath" "PASS" "Green"
} catch {
    Write-Step "Could not create Start Menu shortcut: $_" "WARN" "Yellow"
}

# 8. Optional Run on Startup
if ($Startup) {
    New-Item -Path $RunRegPath -Force | Out-Null
    Set-ItemProperty -Path $RunRegPath -Name $RunValueName -Value "`"$InstalledExe`""
    Write-Step "Enabled Run on Startup in HKCU Run registry" "PASS" "Green"
}

# 9. Launch in background & verify
Write-Host "`n=== Starting Background Tray App ===" -ForegroundColor Cyan
Start-Process -FilePath $InstalledExe -WorkingDirectory $InstallDir

$port = if ($env:AFTERTONE_PLUGIN_PORT) { $env:AFTERTONE_PLUGIN_PORT } else { "59876" }
$expectedHost = if ($TailscaleIp) { "${TailscaleIp}:${port}" } else { "127.0.0.1:${port}" }
$healthUrl = "http://127.0.0.1:${port}/healthz"
if ($TailscaleIp) {
    $healthUrl = "http://${TailscaleIp}:${port}/healthz"
}

$healthy = $false
for ($i = 0; $i -lt 15; $i++) {
    Start-Sleep -Milliseconds 300
    try {
        $hz = Invoke-RestMethod -Uri $healthUrl -TimeoutSec 2
        if ($hz.ok) {
            $healthy = $true
            break
        }
    } catch { }
}

if ($healthy) {
    Write-Step "Background tray server is running and healthy!" "PASS" "Green"
} else {
    Write-Step "App launched; if port $port was slow to bind, check the Windows hidden app icons tray." "WARN" "Yellow"
}

if ($TempCloneDir -and (Test-Path $TempCloneDir)) {
    Remove-Item -Path $TempCloneDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "`nBitChord Addon Manifest URL:" -ForegroundColor Cyan
Write-Host "  http://${expectedHost}/manifest.json" -ForegroundColor White
Write-Host "`nTip: Right-click or left-click the AfterTone icon in Windows hidden app icons to Copy URL or toggle 'Run on Startup'." -ForegroundColor Gray
