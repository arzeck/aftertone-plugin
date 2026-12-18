<#
.SYNOPSIS
    Checks requirements, builds, and installs AfterTone BitChord Addon into %APPDATA%\aftertone.

.PARAMETER Startup
    Enables "Run on Startup" in HKCU\Software\Microsoft\Windows\CurrentVersion\Run.

.PARAMETER Uninstall
    Stops AfterTone Plugin, removes startup registration, Start Menu shortcut, and %APPDATA%\aftertone.

.PARAMETER SkipBuild
    Installs an existing target\release\aftertone-plugin.exe without running cargo build.

.PARAMETER RepoUrl
    GitHub repository URL for remote/iex installs.

.PARAMETER Branch
    GitHub branch name for remote/iex installs.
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
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$IsIexMode = [string]::IsNullOrWhiteSpace($PSScriptRoot)
$InstallDir = Join-Path $env:APPDATA "aftertone"
$ExeName = "aftertone-plugin.exe"
$InstalledExe = Join-Path $InstallDir $ExeName
$RunRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "AfterTonePlugin"
$ShortcutPath = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\AfterTone Plugin.lnk"
$Port = if ($env:AFTERTONE_PLUGIN_PORT) { $env:AFTERTONE_PLUGIN_PORT } else { "59876" }

function Write-Step([string]$Label, [string]$Status, [string]$Color = "Cyan") {
    Write-Host ("[{0}] {1}" -f $Status, $Label) -ForegroundColor $Color
}

function Stop-Install([string]$Message, [int]$Code = 1) {
    Write-Step $Message "FAIL" "Red"
    if ($IsIexMode) {
        # Avoid closing the user's PowerShell window when run via `irm ... | iex`.
        throw $Message
    }
    exit $Code
}

function Update-ProcessPath {
    $machinePath = [System.Environment]::GetEnvironmentVariable("Path", "Machine")
    $userPath = [System.Environment]::GetEnvironmentVariable("Path", "User")
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    $parts = @($machinePath, $userPath, $cargoBin) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $env:Path = ($parts -join ";")
}

function Invoke-NativeQuiet([string]$FilePath, [string[]]$Arguments) {
    # PowerShell 5.1 turns native stderr into terminating errors when $ErrorActionPreference = "Stop".
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $FilePath @Arguments 2>$null
        return [PSCustomObject]@{
            ExitCode = $LASTEXITCODE
            Output   = ($output | Out-String).Trim()
        }
    } catch {
        return [PSCustomObject]@{
            ExitCode = 1
            Output   = ""
        }
    } finally {
        $ErrorActionPreference = $prev
    }
}

function Invoke-NativeVisible([string]$FilePath, [string[]]$Arguments) {
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $FilePath @Arguments
        return $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prev
    }
}

function Save-RemoteFile([string]$Url, [string]$OutFile) {
    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    if ($curl) {
        $code = Invoke-NativeVisible "curl.exe" @("-fsSL", "--retry", "2", "--max-time", "60", "-o", $OutFile, $Url)
        if ($code -eq 0 -and (Test-Path $OutFile) -and (Get-Item $OutFile).Length -gt 0) {
            return $true
        }
    }
    try {
        Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -TimeoutSec 60
        return (Test-Path $OutFile) -and (Get-Item $OutFile).Length -gt 0
    } catch {
        return $false
    }
}

function Get-LatestCommitSha([string]$RepoUrl, [string]$Branch) {
    $repoSlug = ($RepoUrl -replace '^https?://github\.com/', '') -replace '\.git$', ''
    $apiUrl = "https://api.github.com/repos/$repoSlug/commits/$Branch"

    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    if ($curl) {
        $res = Invoke-NativeQuiet "curl.exe" @("-fsSL", "--max-time", "10", "-H", "User-Agent: aftertone-plugin-installer", "-H", "Accept: application/vnd.github+json", $apiUrl)
        if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.Output)) {
            try {
                $obj = $res.Output | ConvertFrom-Json
                if ($obj.sha -and $obj.sha -match '^[0-9a-fA-F]{7,40}$') {
                    return $obj.sha.Trim()
                }
            } catch { }
        }
    }

    try {
        $commitInfo = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "aftertone-plugin-installer"; "Accept" = "application/vnd.github+json" } -TimeoutSec 10
        if ($commitInfo.sha -and $commitInfo.sha -match '^[0-9a-fA-F]{7,40}$') {
            return $commitInfo.sha.Trim()
        }
    } catch { }
    return $null
}

function Stop-AfterTonePlugin {
    $procs = Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue
    if ($procs) {
        Write-Step "Stopping running aftertone-plugin process(es)..." "INFO" "Yellow"
        $procs | Stop-Process -Force -ErrorAction SilentlyContinue
        $procs | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 400
    }
}

function Copy-WithRetry([string]$Source, [string]$Destination) {
    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            Copy-Item -Path $Source -Destination $Destination -Force -ErrorAction Stop
            return
        } catch {
            if ($attempt -eq 1 -and (Test-Path $Destination)) {
                # If Windows still holds the executable image mapped, move it aside first.
                $oldPath = "$Destination.old"
                Remove-Item -Path $oldPath -Force -ErrorAction SilentlyContinue
                try { Move-Item -Path $Destination -Destination $oldPath -Force -ErrorAction Stop } catch { }
            }
            if ($attempt -eq 5) {
                throw
            }
            Start-Sleep -Milliseconds (300 * $attempt)
        }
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
    if (-not $IsIexMode) { exit 0 }
    return
}

$TempRoot = $null
$PrevBuildCommit = $env:AFTERTONE_BUILD_COMMIT

try {
    Write-Host "`n=== AfterTone Plugin Requirement Check ===" -ForegroundColor Cyan

    # 1. Windows OS Check
    if ($env:OS -ne "Windows_NT") {
        Stop-Install "This installer targets Windows (detected OS: $env:OS)."
    }
    Write-Step "Operating System: Windows ($env:PROCESSOR_ARCHITECTURE)" "PASS" "Green"

    # Refresh PATH so newly installed Rust/Cargo, git, or yt-dlp are picked up.
    Update-ProcessPath

    # 2. Resolve source directory (supports both local .\install.ps1 and `irm ... | iex`)
    $SourceDir = $PSScriptRoot
    $IsLocalRepo = (-not [string]::IsNullOrWhiteSpace($SourceDir)) -and (Test-Path (Join-Path $SourceDir "Cargo.toml"))

    if (-not $IsLocalRepo) {
        $TempRoot = Join-Path $env:TEMP ("aftertone-plugin-install-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
        New-Item -ItemType Directory -Force -Path $TempRoot | Out-Null
        Write-Step "Remote/iex mode: fetching source from $RepoUrl ($Branch)..." "INFO" "Cyan"

        $fetched = $false
        $gitCmd = Get-Command "git" -ErrorAction SilentlyContinue
        if ($gitCmd) {
            $cloneDir = Join-Path $TempRoot "repo"
            $gitCode = Invoke-NativeVisible "git" @("clone", "--depth", "1", "--branch", $Branch, "$RepoUrl.git", $cloneDir)
            if ($gitCode -eq 0 -and (Test-Path (Join-Path $cloneDir "Cargo.toml"))) {
                $SourceDir = $cloneDir
                $fetched = $true
            } else {
                Write-Step "git clone failed; falling back to GitHub ZIP download..." "WARN" "Yellow"
            }
        }

        if (-not $fetched) {
            $zipUrl = "$RepoUrl/archive/refs/heads/$Branch.zip"
            $zipPath = Join-Path $TempRoot "source.zip"
            $extractDir = Join-Path $TempRoot "extracted"
            if (-not (Save-RemoteFile $zipUrl $zipPath)) {
                Stop-Install "Failed to download source archive from $zipUrl"
            }
            Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force
            Remove-Item -Path $zipPath -Force -ErrorAction SilentlyContinue
            $extracted = Get-ChildItem -Path $extractDir -Directory | Select-Object -First 1
            if (-not $extracted -or -not (Test-Path (Join-Path $extracted.FullName "Cargo.toml"))) {
                Stop-Install "Downloaded source archive did not contain Cargo.toml"
            }
            $SourceDir = $extracted.FullName
        }

        Write-Step "Source ready at $SourceDir" "PASS" "Green"
    }

    # 3. Check Rust / Cargo (if building)
    $PrebuiltExe = Join-Path $SourceDir "target\release\$ExeName"
    $NeedsBuild = (-not $SkipBuild) -or (-not (Test-Path $PrebuiltExe))
    $CargoCmd = Get-Command "cargo" -ErrorAction SilentlyContinue
    $RustcCmd = Get-Command "rustc" -ErrorAction SilentlyContinue

    if ($NeedsBuild) {
        if (-not $CargoCmd -or -not $RustcCmd) {
            Write-Host "Install Rust via: winget install Rustlang.Rustup" -ForegroundColor Yellow
            Stop-Install "Rust toolchain (cargo / rustc) is not installed or not on PATH."
        }
        $rustcRes = Invoke-NativeQuiet "rustc" @("--version")
        Write-Step "Rust toolchain: $($rustcRes.Output)" "PASS" "Green"
    } else {
        Write-Step "Using existing binary: $PrebuiltExe" "PASS" "Green"
    }

    # 4. Check yt-dlp (required for YouTube fallback)
    $YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
    if (-not $YtDlpCmd) {
        Write-Step "yt-dlp not found on PATH (needed for YouTube fallback)." "WARN" "Yellow"
        $winget = Get-Command "winget" -ErrorAction SilentlyContinue
        if ($winget -and [Environment]::UserInteractive) {
            try {
                $reply = Read-Host "Install yt-dlp automatically with winget? [Y/n]"
                if ([string]::IsNullOrWhiteSpace($reply) -or $reply -match "^[Yy]") {
                    $null = Invoke-NativeVisible "winget" @("install", "--id", "yt-dlp.yt-dlp", "-e", "--accept-source-agreements", "--accept-package-agreements")
                    Update-ProcessPath
                    $YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
                }
            } catch { }
        }
        if (-not $YtDlpCmd) {
            Write-Step "yt-dlp is still missing. JioSaavn 320kbps will work, but YouTube fallback requires yt-dlp on PATH." "WARN" "Yellow"
        }
    }
    if ($YtDlpCmd) {
        $ytRes = Invoke-NativeQuiet "yt-dlp" @("--version")
        Write-Step "yt-dlp: $($ytRes.Output) ($($YtDlpCmd.Source))" "PASS" "Green"
    }

    # 5. Check Tailscale (optional)
    $TailscaleIp = $null
    $TailscaleCmd = Get-Command "tailscale" -ErrorAction SilentlyContinue
    if ($TailscaleCmd) {
        $tsRes = Invoke-NativeQuiet "tailscale" @("status", "--json")
        if ($tsRes.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($tsRes.Output)) {
            try {
                $tsJson = $tsRes.Output | ConvertFrom-Json
                if ($tsJson.BackendState -eq "Running" -and $tsJson.Self.Online -ne $false) {
                    $TailscaleIp = $tsJson.Self.TailscaleIPs | Where-Object { $_ -match '^100\.' } | Select-Object -First 1
                }
            } catch { }
        }
    }
    if ($TailscaleIp) {
        Write-Step "Tailscale connected: $TailscaleIp (stream URLs will route through Tailscale)" "PASS" "Green"
    } else {
        Write-Step "Tailscale not connected (will use 127.0.0.1)" "INFO" "Gray"
    }

    # 6. Resolve current commit SHA for auto-updater tracking
    $CommitSha = $null
    if (Test-Path (Join-Path $SourceDir ".git")) {
        $gitShaRes = Invoke-NativeQuiet "git" @("-C", $SourceDir, "rev-parse", "HEAD")
        if ($gitShaRes.ExitCode -eq 0 -and $gitShaRes.Output -match '^[0-9a-fA-F]{7,40}$') {
            $CommitSha = $gitShaRes.Output.Trim()
        }
    }
    if (-not $CommitSha) {
        $CommitSha = Get-LatestCommitSha $RepoUrl $Branch
    }
    if ($CommitSha) {
        Write-Step "Tracking commit: $($CommitSha.Substring(0, 7))" "INFO" "Gray"
    }

    # 7. Build Release Binary (with 1 retry for transient Windows file locks)
    if ($NeedsBuild) {
        Write-Host "`n=== Building Release Binary ===" -ForegroundColor Cyan
        Push-Location $SourceDir
        try {
            Stop-AfterTonePlugin
            if ($CommitSha) {
                $env:AFTERTONE_BUILD_COMMIT = $CommitSha
            }
            $buildCode = Invoke-NativeVisible "cargo" @("build", "--release")
            if ($buildCode -ne 0) {
                Write-Step "Build hit an error; retrying once after brief pause..." "WARN" "Yellow"
                Start-Sleep -Seconds 2
                $buildCode = Invoke-NativeVisible "cargo" @("build", "--release")
            }
            if ($buildCode -ne 0) {
                Stop-Install "cargo build --release failed (exit code $buildCode)." $buildCode
            }
        } finally {
            Pop-Location
        }
    }

    if (-not (Test-Path $PrebuiltExe)) {
        Stop-Install "Release binary not found at $PrebuiltExe"
    }

    # 8. Install to %APPDATA%\aftertone
    Write-Host "`n=== Installing to $InstallDir ===" -ForegroundColor Cyan
    Stop-AfterTonePlugin

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-WithRetry -Source $PrebuiltExe -Destination $InstalledExe

    if ($CommitSha) {
        Set-Content -Path (Join-Path $InstallDir "commit.txt") -Value $CommitSha -Encoding Ascii -NoNewline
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

    # 9. Start Menu Shortcut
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

    # 10. Optional Run on Startup
    if ($Startup) {
        New-Item -Path $RunRegPath -Force | Out-Null
        Set-ItemProperty -Path $RunRegPath -Name $RunValueName -Value "`"$InstalledExe`""
        Write-Step "Enabled Run on Startup in HKCU Run registry" "PASS" "Green"
    }

    # 11. Launch in background & verify
    Write-Host "`n=== Starting Background Tray App ===" -ForegroundColor Cyan
    $appProc = Start-Process -FilePath $InstalledExe -WorkingDirectory $InstallDir -PassThru

    $expectedHost = if ($TailscaleIp) { "${TailscaleIp}:${Port}" } else { "127.0.0.1:${Port}" }
    $healthUrls = @("http://127.0.0.1:${Port}/healthz")
    if ($TailscaleIp) {
        $healthUrls = @("http://${TailscaleIp}:${Port}/healthz", "http://127.0.0.1:${Port}/healthz")
    }

    $healthy = $false
    $healthInfo = $null
    for ($i = 0; $i -lt 20; $i++) {
        Start-Sleep -Milliseconds 300
        foreach ($url in $healthUrls) {
            try {
                $hz = Invoke-RestMethod -Uri $url -TimeoutSec 2
                if ($hz.ok) {
                    $healthy = $true
                    $healthInfo = $hz
                    break
                }
            } catch { }
        }
        if ($healthy) { break }
    }

    if ($healthy) {
        $shownHost = if ($healthInfo.host) { $healthInfo.host } else { $expectedHost }
        $shortCommit = if ($healthInfo.commit -and $healthInfo.commit.Length -ge 7) { $healthInfo.commit.Substring(0, 7) } else { "unknown" }
        Write-Step "Background tray server is running (PID $($appProc.Id), commit $shortCommit)!" "PASS" "Green"
        $expectedHost = $shownHost
    } else {
        Write-Step "App launched (PID $($appProc.Id)); if port $Port was slow to bind, check the Windows hidden app icons tray." "WARN" "Yellow"
    }

    Write-Host "`nBitChord Addon Manifest URL:" -ForegroundColor Cyan
    Write-Host "  http://${expectedHost}/manifest.json" -ForegroundColor White
    Write-Host "`nTip: Right-click or left-click the AfterTone icon in Windows hidden app icons to Copy URL, Check for Updates, or toggle 'Run on Startup'." -ForegroundColor Gray
} finally {
    if ($null -eq $PrevBuildCommit) {
        Remove-Item Env:AFTERTONE_BUILD_COMMIT -ErrorAction SilentlyContinue
    } else {
        $env:AFTERTONE_BUILD_COMMIT = $PrevBuildCommit
    }
    if ($TempRoot -and (Test-Path $TempRoot)) {
        Remove-Item -Path $TempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
