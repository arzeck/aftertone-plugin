<#
.SYNOPSIS
    Checks requirements, builds, and installs AfterTone BitChord Addon into %APPDATA%\aftertone.

.PARAMETER Startup
    Enables "Run on Startup" in HKCU\Software\Microsoft\Windows\CurrentVersion\Run.

.PARAMETER Uninstall
    Stops AfterTone Plugin, removes startup registration, Start Menu shortcut, and plugin files in %APPDATA%\aftertone.

.PARAMETER SkipBuild
    Installs an existing built aftertone-plugin.exe without running cargo build.

.PARAMETER Port
    TCP port for the addon HTTP server (1-65535). Defaults to AFTERTONE_PLUGIN_PORT or 59876.

.PARAMETER RepoUrl
    GitHub repository URL for remote/iex installs.

.PARAMETER Branch
    GitHub branch name for remote/iex installs (unpinned; emits a warning unless -Ref is given).

.PARAMETER Ref
    Pinned commit SHA or tag to install (overrides -Branch).

.PARAMETER BuildFromSource
    Skips pre-built GitHub Releases and builds from source (installs Rust and MSVC Build Tools if missing).

.PARAMETER Sha256
    Optional expected 64-char SHA-256 hex digest override when verifying a downloaded release binary.
#>
[CmdletBinding()]
param(
    [switch]$Startup,
    [switch]$Uninstall,
    [switch]$SkipBuild,
    [int]$Port = 0,
    [string]$RepoUrl = "https://github.com/arzeck/aftertone-plugin",
    [string]$Branch = "main",
    [string]$Ref = "",
    [switch]$BuildFromSource,
    [string]$Sha256 = ""
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$IsIexMode = [string]::IsNullOrWhiteSpace($PSScriptRoot) -and [string]::IsNullOrWhiteSpace($PSCommandPath)
$InstallDir = Join-Path $env:APPDATA "aftertone"
$ExeName = "aftertone-plugin.exe"
$InstalledExe = Join-Path $InstallDir $ExeName
$InstalledIcon = Join-Path $InstallDir "aftertone.ico"
$LogFilePath = Join-Path $InstallDir "aftertone.log"
$RunRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "AfterTonePlugin"
$ShortcutPath = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\AfterTone Plugin.lnk"

function Write-Step([string]$Label, [string]$Status, [string]$Color = "Cyan") {
    Write-Host ("[{0}] {1}" -f $Status, $Label) -ForegroundColor $Color
}

function Stop-Install([string]$Message, [int]$Code = 1) {
    Write-Step $Message "FAIL" "Red"
    if ($IsIexMode) {
        # Never call exit in iex/scriptblock mode so the caller's shell stays open.
        throw $Message
    }
    exit $Code
}

function Resolve-InstallPort([int]$RequestedPort, [string]$EnvPortValue) {
    $resolved = $RequestedPort
    if ($resolved -eq 0) {
        if (-not [string]::IsNullOrWhiteSpace($EnvPortValue)) {
            $parsed = 0
            if (-not [int]::TryParse($EnvPortValue.Trim(), [ref]$parsed)) {
                throw "Invalid AFTERTONE_PLUGIN_PORT value: '$EnvPortValue'."
            }
            $resolved = $parsed
        } else {
            $resolved = 59876
        }
    }
    if ($resolved -lt 1 -or $resolved -gt 65535) {
        throw "Invalid port: $resolved. Port must be between 1 and 65535."
    }
    return $resolved
}

function Update-ProcessPath {
    $currentParts = if ($env:Path) { $env:Path -split ";" } else { @() }
    $machineRaw = [System.Environment]::GetEnvironmentVariable("Path", "Machine")
    $userRaw = [System.Environment]::GetEnvironmentVariable("Path", "User")
    $machineParts = if ($machineRaw) { $machineRaw -split ";" } else { @() }
    $userParts = if ($userRaw) { $userRaw -split ";" } else { @() }
    $cargoBin = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
        Join-Path $env:CARGO_HOME "bin"
    } else {
        Join-Path $env:USERPROFILE ".cargo\bin"
    }
    $localYtDlp = Join-Path $env:LOCALAPPDATA "Programs\yt-dlp"

    $seen = New-Object "System.Collections.Generic.HashSet[string]" ([System.StringComparer]::OrdinalIgnoreCase)
    $merged = New-Object "System.Collections.Generic.List[string]"

    foreach ($entry in @($currentParts + $machineParts + $userParts + @($cargoBin, $localYtDlp))) {
        if ([string]::IsNullOrWhiteSpace($entry)) { continue }
        $trimmed = $entry.Trim()
        if ($seen.Add($trimmed)) {
            $merged.Add($trimmed)
        }
    }
    $env:Path = ($merged -join ";")
}

function Add-UserPathEntry([string]$Directory) {
    if ([string]::IsNullOrWhiteSpace($Directory)) { return }
    $target = $Directory.Trim().TrimEnd("\")
    $userRaw = [System.Environment]::GetEnvironmentVariable("Path", "User")
    $parts = if ($userRaw) { $userRaw -split ";" } else { @() }
    $seen = New-Object "System.Collections.Generic.HashSet[string]" ([System.StringComparer]::OrdinalIgnoreCase)
    $updated = New-Object "System.Collections.Generic.List[string]"

    foreach ($entry in $parts) {
        if ([string]::IsNullOrWhiteSpace($entry)) { continue }
        $trimmed = $entry.Trim()
        if ($seen.Add($trimmed.TrimEnd("\"))) {
            $updated.Add($trimmed)
        }
    }
    if ($seen.Add($target)) {
        $updated.Add($target)
        [System.Environment]::SetEnvironmentVariable("Path", ($updated -join ";"), "User")
    }
    Update-ProcessPath
}

function Get-RustupInitUrl([string]$Arch) {
    switch ($Arch) {
        "ARM64" { return "https://win.rustup.rs/aarch64" }
        "x86" { return "https://win.rustup.rs/i686" }
        default { return "https://win.rustup.rs/x86_64" }
    }
}

function Install-RustToolchain([string]$Arch, [string]$DownloadDir) {
    $winget = Get-Command "winget" -ErrorAction SilentlyContinue
    if ($winget) {
        Write-Step "Installing Rust toolchain via winget..." "INFO" "Cyan"
        $null = Invoke-NativeVisible "winget" @("install", "--id", "Rustlang.Rustup", "-e", "--accept-source-agreements", "--accept-package-agreements")
        Update-ProcessPath
    }

    if (-not (Get-Command "cargo" -ErrorAction SilentlyContinue) -or -not (Get-Command "rustc" -ErrorAction SilentlyContinue)) {
        $rustupUrl = Get-RustupInitUrl -Arch $Arch
        $targetDir = if ($DownloadDir -and (Test-Path -LiteralPath $DownloadDir)) { $DownloadDir } else { $env:TEMP }
        $rustupExe = Join-Path $targetDir "rustup-init.exe"
        Write-Step "Downloading official Rust installer from $rustupUrl..." "INFO" "Cyan"
        try {
            if (Save-RemoteFile $rustupUrl $rustupExe) {
                Write-Step "Running rustup-init.exe (-y --default-toolchain stable --profile minimal)..." "INFO" "Cyan"
                $proc = Start-Process -FilePath $rustupExe -ArgumentList @("-y", "--default-toolchain", "stable", "--profile", "minimal") -Wait -NoNewWindow -PassThru
                if ($proc.ExitCode -ne 0) {
                    Write-Step "rustup-init.exe exited with code $($proc.ExitCode)." "WARN" "Yellow"
                }
            } else {
                Write-Step "Failed to download rustup-init.exe from $rustupUrl." "WARN" "Yellow"
            }
        } finally {
            Remove-Item -LiteralPath $rustupExe -Force -ErrorAction SilentlyContinue
        }
        Update-ProcessPath
    }

    if ((Get-Command "cargo" -ErrorAction SilentlyContinue) -and (Get-Command "rustc" -ErrorAction SilentlyContinue)) {
        $rustcRes = Invoke-NativeQuiet "rustc" @("--version")
        if (($rustcRes.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($rustcRes.Output)) -and (Get-Command "rustup" -ErrorAction SilentlyContinue)) {
            Write-Step "Configuring default Rust toolchain (rustup default stable)..." "INFO" "Cyan"
            $null = Invoke-NativeVisible "rustup" @("default", "stable")
            Update-ProcessPath
        }
    }

    return ((Get-Command "cargo" -ErrorAction SilentlyContinue) -and (Get-Command "rustc" -ErrorAction SilentlyContinue))
}

function Install-MsvcBuildTools([string]$DownloadDir) {
    $rebootRequired = $false
    $winget = Get-Command "winget" -ErrorAction SilentlyContinue
    if ($winget) {
        Write-Step "Installing MSVC C++ Build Tools via winget (this may take a few minutes)..." "INFO" "Cyan"
        $wingetArgs = 'install --id Microsoft.VisualStudio.2022.BuildTools -e --accept-source-agreements --accept-package-agreements --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"'
        $proc = Start-Process -FilePath $winget.Source -ArgumentList $wingetArgs -Wait -NoNewWindow -PassThru
        if ($proc.ExitCode -eq 3010) {
            $rebootRequired = $true
        }
        Update-ProcessPath
    }

    if (-not (Test-MsvcBuildTools)) {
        $vsUrl = "https://aka.ms/vs/17/release/vs_BuildTools.exe"
        $targetDir = if ($DownloadDir -and (Test-Path -LiteralPath $DownloadDir)) { $DownloadDir } else { $env:TEMP }
        $vsExe = Join-Path $targetDir "vs_BuildTools.exe"
        Write-Step "Downloading official Visual Studio Build Tools bootstrapper..." "INFO" "Cyan"
        try {
            if (Save-RemoteFile $vsUrl $vsExe) {
                Write-Step "Installing MSVC C++ Build Tools (this may take a few minutes)..." "INFO" "Cyan"
                $proc = Start-Process -FilePath $vsExe -ArgumentList @("--quiet", "--wait", "--norestart", "--add", "Microsoft.VisualStudio.Workload.VCTools", "--includeRecommended") -Wait -PassThru
                if ($proc.ExitCode -eq 3010) {
                    $rebootRequired = $true
                } elseif ($proc.ExitCode -ne 0) {
                    Write-Step "vs_BuildTools.exe exited with code $($proc.ExitCode)." "WARN" "Yellow"
                }
            } else {
                Write-Step "Failed to download Visual Studio Build Tools from $vsUrl." "WARN" "Yellow"
            }
        } finally {
            Remove-Item -LiteralPath $vsExe -Force -ErrorAction SilentlyContinue
        }
        Update-ProcessPath
    }

    return [PSCustomObject]@{
        Available      = (Test-MsvcBuildTools)
        RebootRequired = $rebootRequired
    }
}

function Install-YtDlp {
    $winget = Get-Command "winget" -ErrorAction SilentlyContinue
    if ($winget) {
        Write-Step "Installing yt-dlp via winget..." "INFO" "Cyan"
        $null = Invoke-NativeVisible "winget" @("install", "--id", "yt-dlp.yt-dlp", "-e", "--accept-source-agreements", "--accept-package-agreements")
        Update-ProcessPath
    }

    if (-not (Get-Command "yt-dlp" -ErrorAction SilentlyContinue)) {
        $ytDir = Join-Path $env:LOCALAPPDATA "Programs\yt-dlp"
        $ytExe = Join-Path $ytDir "yt-dlp.exe"
        $ytUrl = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
        Write-Step "Downloading yt-dlp.exe from GitHub releases..." "INFO" "Cyan"
        New-Item -ItemType Directory -Force -Path $ytDir | Out-Null
        if (Save-RemoteFile $ytUrl $ytExe) {
            Add-UserPathEntry -Directory $ytDir
        } else {
            Write-Step "Failed to download yt-dlp.exe from $ytUrl." "WARN" "Yellow"
        }
    }

    return ($null -ne (Get-Command "yt-dlp" -ErrorAction SilentlyContinue))
}

function Invoke-NativeQuiet([string]$FilePath, [string[]]$Arguments) {
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $FilePath @Arguments 2>$null
        return [PSCustomObject]@{
            ExitCode = [int]$LASTEXITCODE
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
    # Stream output directly to host so stdout never leaks into the integer return value.
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $FilePath @Arguments | Out-Host
        return [int]$LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prev
    }
}

function Find-CargoManifestDir([string]$RootDir) {
    if ([string]::IsNullOrWhiteSpace($RootDir) -or -not (Test-Path -LiteralPath $RootDir)) {
        return $null
    }
    $rootCargo = Join-Path $RootDir "Cargo.toml"
    if (Test-Path -LiteralPath $rootCargo) {
        return $RootDir
    }
    $subDirs = Get-ChildItem -LiteralPath $RootDir -Directory -ErrorAction SilentlyContinue
    foreach ($dir in $subDirs) {
        $candidate = Join-Path $dir.FullName "Cargo.toml"
        if (Test-Path -LiteralPath $candidate) {
            return $dir.FullName
        }
    }
    return $null
}

function Resolve-CargoTargetDir([string]$ManifestDir) {
    $fallback = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
        if ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
            $env:CARGO_TARGET_DIR
        } else {
            Join-Path $ManifestDir $env:CARGO_TARGET_DIR
        }
    } else {
        Join-Path $ManifestDir "target"
    }

    $cargoCmd = Get-Command "cargo" -ErrorAction SilentlyContinue
    if (-not $cargoCmd) {
        return $fallback
    }

    $manifestPath = Join-Path $ManifestDir "Cargo.toml"
    $res = Invoke-NativeQuiet "cargo" @("metadata", "--format-version", "1", "--no-deps", "--manifest-path", $manifestPath)
    if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.Output)) {
        try {
            $meta = $res.Output | ConvertFrom-Json
            if ($meta -and -not [string]::IsNullOrWhiteSpace($meta.target_directory)) {
                return [string]$meta.target_directory
            }
        } catch { }
    }
    return $fallback
}

function Test-MsvcBuildTools {
    if ((Get-Command "link.exe" -ErrorAction SilentlyContinue) -and (Get-Command "cl.exe" -ErrorAction SilentlyContinue)) {
        return $true
    }
    $vswhereCandidates = @(
        "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe",
        "$env:ProgramFiles\Microsoft Visual Studio\Installer\vswhere.exe"
    )
    foreach ($vswhere in $vswhereCandidates) {
        if (Test-Path -LiteralPath $vswhere) {
            $res = Invoke-NativeQuiet $vswhere @("-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath")
            if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.Output)) {
                return $true
            }
        }
    }
    return $false
}

function Save-RemoteFile([string]$Url, [string]$OutFile) {
    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    if ($curl) {
        $code = Invoke-NativeVisible "curl.exe" @("-fsSL", "--retry", "2", "--max-time", "60", "-o", $OutFile, $Url)
        if ($code -eq 0 -and (Test-Path -LiteralPath $OutFile) -and (Get-Item -LiteralPath $OutFile).Length -gt 0) {
            return $true
        }
    }
    try {
        Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -TimeoutSec 60
        return (Test-Path -LiteralPath $OutFile) -and (Get-Item -LiteralPath $OutFile).Length -gt 0
    } catch {
        return $false
    }
}

function Get-LatestCommitSha([string]$RepoUrl, [string]$GitRef) {
    $repoSlug = ($RepoUrl -replace '^https?://github\.com/', '') -replace '\.git$', ''
    $apiUrl = "https://api.github.com/repos/$repoSlug/commits/$GitRef"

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

function Find-Sha256InChecksumFile([string]$Content, [string]$FileName) {
    if ([string]::IsNullOrWhiteSpace($Content)) {
        return $null
    }
    $lines = @($Content -split "\r?\n" | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" })
    if ($lines.Count -eq 1 -and $lines[0] -match '^[0-9a-fA-F]{64}$') {
        return $lines[0].ToLowerInvariant()
    }
    foreach ($line in $lines) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $hash = $Matches[1].ToLowerInvariant()
            $entryName = $Matches[2].Trim()
            $entryLeaf = Split-Path -Leaf $entryName
            if ($entryName -ieq $FileName -or $entryLeaf -ieq $FileName) {
                return $hash
            }
        }
    }
    return $null
}

function Get-GitHubRelease([string]$RepoUrl, [string]$Tag = "") {
    $repoSlug = ($RepoUrl -replace '^https?://github\.com/', '') -replace '\.git$', ''
    $apiUrl = if ([string]::IsNullOrWhiteSpace($Tag)) {
        "https://api.github.com/repos/$repoSlug/releases/latest"
    } else {
        "https://api.github.com/repos/$repoSlug/releases/tags/$Tag"
    }

    $curl = Get-Command "curl.exe" -ErrorAction SilentlyContinue
    if ($curl) {
        $res = Invoke-NativeQuiet "curl.exe" @("-fsSL", "--max-time", "15", "-H", "User-Agent: aftertone-plugin-installer", "-H", "Accept: application/vnd.github+json", $apiUrl)
        if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.Output)) {
            try {
                $obj = $res.Output | ConvertFrom-Json
                if ($obj -and $obj.assets) {
                    return $obj
                }
            } catch { }
        }
    }

    try {
        $rel = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "aftertone-plugin-installer"; "Accept" = "application/vnd.github+json" } -TimeoutSec 15
        if ($rel -and $rel.assets) {
            return $rel
        }
    } catch { }
    return $null
}

function Save-PrebuiltRelease($Release, [string]$OutDir, [string]$BinaryName, [string]$Sha256Override = "") {
    if (-not $Release -or -not $Release.assets) {
        return $null
    }
    $assets = @($Release.assets)
    $binAsset = $assets | Where-Object { $_.name -ieq $BinaryName } | Select-Object -First 1
    if (-not $binAsset) {
        return $null
    }

    $expectedHash = $null
    if (-not [string]::IsNullOrWhiteSpace($Sha256Override)) {
        if ($Sha256Override.Trim() -notmatch '^[0-9a-fA-F]{64}$') {
            Stop-Install "Invalid -Sha256 value (expected 64 hex characters)."
        }
        $expectedHash = $Sha256Override.Trim().ToLowerInvariant()
    } else {
        $sumAsset = $assets | Where-Object { $_.name -ieq "$BinaryName.sha256" -or $_.name -ieq "SHA256SUMS" } | Select-Object -First 1
        if (-not $sumAsset) {
            return [PSCustomObject]@{
                Found = $false
                Error = "Release '$($Release.tag_name)' is missing a SHA-256 checksum asset ($BinaryName.sha256 or SHA256SUMS)."
            }
        }
        $sumPath = Join-Path $OutDir "$BinaryName.sha256"
        if (-not (Save-RemoteFile $sumAsset.browser_download_url $sumPath)) {
            return [PSCustomObject]@{
                Found = $false
                Error = "Failed to download checksum asset from $($sumAsset.browser_download_url)."
            }
        }
        $sumContent = Get-Content -LiteralPath $sumPath -Raw -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $sumPath -Force -ErrorAction SilentlyContinue
        $expectedHash = Find-Sha256InChecksumFile -Content $sumContent -FileName $BinaryName
        if (-not $expectedHash) {
            return [PSCustomObject]@{
                Found = $false
                Error = "No valid SHA-256 entry for $BinaryName found in $($sumAsset.name)."
            }
        }
    }

    $exeOut = Join-Path $OutDir $BinaryName
    Write-Step "Downloading pre-built release $($Release.tag_name) ($BinaryName)..." "INFO" "Cyan"
    if (-not (Save-RemoteFile $binAsset.browser_download_url $exeOut)) {
        return [PSCustomObject]@{
            Found = $false
            Error = "Failed to download pre-built binary from $($binAsset.browser_download_url)."
        }
    }

    $actualHash = (Get-FileHash -LiteralPath $exeOut -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        Remove-Item -LiteralPath $exeOut -Force -ErrorAction SilentlyContinue
        Stop-Install "Pre-built binary SHA-256 verification failed for release '$($Release.tag_name)' (expected $expectedHash, got $actualHash)."
    }

    $commitSha = $null
    foreach ($extraName in @("commit.txt", "aftertone.ico", "README.md", "LICENSE")) {
        $extraAsset = $assets | Where-Object { $_.name -ieq $extraName } | Select-Object -First 1
        if ($extraAsset) {
            $extraOut = Join-Path $OutDir $extraName
            $null = Save-RemoteFile $extraAsset.browser_download_url $extraOut
        }
    }
    $commitFile = Join-Path $OutDir "commit.txt"
    if (Test-Path -LiteralPath $commitFile) {
        $rawCommit = (Get-Content -LiteralPath $commitFile -Raw -ErrorAction SilentlyContinue).Trim()
        if ($rawCommit -match '^[0-9a-fA-F]{7,40}$') {
            $commitSha = $rawCommit
        }
    }
    if (-not $commitSha -and $Release.target_commitish -and ($Release.target_commitish.Trim() -match '^[0-9a-fA-F]{7,40}$')) {
        $commitSha = $Release.target_commitish.Trim()
    }

    return [PSCustomObject]@{
        Found   = $true
        ExePath = $exeOut
        Tag     = [string]$Release.tag_name
        Commit  = $commitSha
        Sha256  = $actualHash
        Error   = $null
    }
}

function Get-InstalledPluginInfo([string]$ExePath, [string]$InstallRoot, [int]$TargetPort) {
    if (-not (Test-Path -LiteralPath $ExePath)) {
        return $null
    }
    $exeHash = $null
    try {
        $exeHash = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash.ToLowerInvariant()
    } catch { }

    $commit = $null
    $commitPath = Join-Path $InstallRoot "commit.txt"
    if (Test-Path -LiteralPath $commitPath) {
        $raw = (Get-Content -LiteralPath $commitPath -Raw -ErrorAction SilentlyContinue)
        if ($raw -and $raw.Trim() -match '^[0-9a-fA-F]{7,40}$') {
            $commit = $raw.Trim()
        }
    }

    $runningVersion = $null
    $runningHealthy = $false
    try {
        $manifestResp = Invoke-WebRequest -Uri "http://127.0.0.1:${TargetPort}/manifest.json" -UseBasicParsing -TimeoutSec 2 -ErrorAction Stop
        if ($manifestResp.StatusCode -eq 200 -and -not [string]::IsNullOrWhiteSpace($manifestResp.Content)) {
            $manifest = $manifestResp.Content | ConvertFrom-Json
            if ($manifest -and $manifest.id -eq "aftertone-plugin") {
                $runningHealthy = $true
                if ($manifest.version) {
                    $runningVersion = [string]$manifest.version
                }
            }
        }
    } catch { }

    return [PSCustomObject]@{
        ExePath        = $ExePath
        Sha256         = $exeHash
        Commit         = $commit
        RunningVersion = $runningVersion
        RunningHealthy = $runningHealthy
    }
}

function Test-IsSameInstalledBinary($InstalledInfo, [string]$NewExeHash) {
    if ($null -eq $InstalledInfo -or [string]::IsNullOrWhiteSpace($InstalledInfo.Sha256) -or [string]::IsNullOrWhiteSpace($NewExeHash)) {
        return $false
    }
    return ($InstalledInfo.Sha256.Trim().ToLowerInvariant() -eq $NewExeHash.Trim().ToLowerInvariant())
}

function Format-VersionLabel([string]$Version, [string]$Commit) {
    $parts = @()
    if (-not [string]::IsNullOrWhiteSpace($Version)) {
        $v = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
        $parts += $v
    }
    if (-not [string]::IsNullOrWhiteSpace($Commit) -and $Commit.Length -ge 7) {
        $parts += "commit $($Commit.Substring(0, 7))"
    }
    if ($parts.Count -eq 0) {
        return "unknown version"
    }
    return ($parts -join ", ")
}

function Update-InstalledAssets([string]$RepoRoot, [string]$ManifestDir, [string]$InstallDir, [string]$InstalledIcon) {
    foreach ($extra in @("README.md", "LICENSE")) {
        if ($RepoRoot) {
            $src = Join-Path $RepoRoot $extra
            if (Test-Path -LiteralPath $src) {
                Copy-Item -LiteralPath $src -Destination (Join-Path $InstallDir $extra) -Force
            }
        }
    }
    $iconCandidates = @()
    if ($ManifestDir) {
        $iconCandidates += (Join-Path $ManifestDir "assets\aftertone.ico")
    }
    if ($RepoRoot) {
        $iconCandidates += (Join-Path $RepoRoot "assets\aftertone.ico")
        $iconCandidates += (Join-Path $RepoRoot "aftertone.ico")
    }
    foreach ($iconSrc in $iconCandidates) {
        if (Test-Path -LiteralPath $iconSrc) {
            Copy-Item -LiteralPath $iconSrc -Destination $InstalledIcon -Force
            break
        }
    }
}

function Restore-PreviousCommitFile([string]$BackupCommitPath, [string]$CommitPath) {
    if ($BackupCommitPath -and (Test-Path -LiteralPath $BackupCommitPath)) {
        try {
            Move-Item -LiteralPath $BackupCommitPath -Destination $CommitPath -Force -ErrorAction Stop
        } catch {
            Write-Step "Could not roll back $BackupCommitPath -> $CommitPath`: $_" "WARN" "Yellow"
        }
    }
}

function Stop-AfterTonePlugin {
    $procs = @(Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue)
    if ($procs.Count -eq 0) {
        return $false
    }
    Write-Step "Stopping running aftertone-plugin process(es)..." "INFO" "Yellow"
    $procs | Stop-Process -Force -ErrorAction SilentlyContinue
    $procs | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 300

    $remaining = @(Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue)
    if ($remaining.Count -gt 0) {
        $pids = ($remaining | ForEach-Object { $_.Id }) -join ", "
        Stop-Install "Could not stop aftertone-plugin (still running PID: $pids). Close it and retry."
    }
    return $true
}

function Backup-AndCopyBinary([string]$Source, [string]$Destination) {
    $backupPath = $null
    if (Test-Path -LiteralPath $Destination) {
        $backupPath = "$Destination.install.old"
        Remove-Item -LiteralPath $backupPath -Force -ErrorAction SilentlyContinue
        Move-Item -LiteralPath $Destination -Destination $backupPath -Force -ErrorAction Stop
    }

    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            Copy-Item -LiteralPath $Source -Destination $Destination -Force -ErrorAction Stop
            return $backupPath
        } catch {
            if ($attempt -eq 5) {
                Restore-PreviousBinary -BackupPath $backupPath -Destination $Destination
                throw
            }
            Start-Sleep -Milliseconds (300 * $attempt)
        }
    }
    return $backupPath
}

function Restore-PreviousBinary([string]$BackupPath, [string]$Destination, [switch]$Restart) {
    if ($BackupPath -and (Test-Path -LiteralPath $BackupPath)) {
        try {
            if (Test-Path -LiteralPath $Destination) {
                Remove-Item -LiteralPath $Destination -Force -ErrorAction SilentlyContinue
            }
            Move-Item -LiteralPath $BackupPath -Destination $Destination -Force -ErrorAction Stop
            Write-Step "Rolled back to previous executable." "INFO" "Yellow"
            if ($Restart) {
                $workDir = Split-Path -Parent $Destination
                Start-Process -FilePath $Destination -WorkingDirectory $workDir | Out-Null
                Write-Step "Restarted previous executable." "INFO" "Yellow"
            }
        } catch {
            Write-Step "Could not roll back $BackupPath -> $Destination`: $_" "WARN" "Yellow"
        }
    }
}

function Test-HealthPayload($Payload, [string]$ExpectedCommit = "") {
    if ($null -eq $Payload) {
        return $false
    }
    $props = $Payload.PSObject.Properties.Name
    if (-not ($props -contains "host") -or [string]::IsNullOrWhiteSpace([string]$Payload.host)) {
        return $false
    }
    if (($props -contains "ok") -and ($Payload.ok -eq $false)) {
        return $false
    }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedCommit) -and ($props -contains "commit") -and -not [string]::IsNullOrWhiteSpace([string]$Payload.commit)) {
        $actual = ([string]$Payload.commit).Trim().ToLowerInvariant()
        $expected = $ExpectedCommit.Trim().ToLowerInvariant()
        if ($actual -ne "unknown" -and -not ($actual.StartsWith($expected) -or $expected.StartsWith($actual))) {
            return $false
        }
    }
    return $true
}

function Get-PortOwner([int]$TargetPort) {
    if (Get-Command "Get-NetTCPConnection" -ErrorAction SilentlyContinue) {
        $conn = Get-NetTCPConnection -LocalPort $TargetPort -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($conn) {
            $owner = Get-Process -Id $conn.OwningProcess -ErrorAction SilentlyContinue
            return [PSCustomObject]@{
                Pid  = [int]$conn.OwningProcess
                Name = if ($owner) { $owner.ProcessName } else { "unknown" }
            }
        }
    }
    return $null
}

function Get-HealthResponse([string[]]$Urls, [string]$ExpectedCommit = "") {
    foreach ($url in $Urls) {
        try {
            $resp = Invoke-WebRequest -Uri $url -UseBasicParsing -TimeoutSec 2 -ErrorAction Stop
            if ($resp.StatusCode -eq 200 -and -not [string]::IsNullOrWhiteSpace($resp.Content)) {
                $payload = $resp.Content | ConvertFrom-Json
                if (Test-HealthPayload -Payload $payload -ExpectedCommit $ExpectedCommit) {
                    return $payload
                }
            }
        } catch { }
    }
    return $null
}

function Show-LogTail([string]$Path, [int]$Lines = 20) {
    if (Test-Path -LiteralPath $Path) {
        Write-Host "`n--- Last $Lines lines of $Path ---" -ForegroundColor Yellow
        Get-Content -LiteralPath $Path -Tail $Lines -ErrorAction SilentlyContinue | ForEach-Object { Write-Host $_ -ForegroundColor DarkGray }
        Write-Host "--- End log ---`n" -ForegroundColor Yellow
    }
}

function Invoke-AfterToneInstall {
    try {
        $Port = Resolve-InstallPort -RequestedPort $Port -EnvPortValue $env:AFTERTONE_PLUGIN_PORT
    } catch {
        Stop-Install $_.Exception.Message
    }

    if ($Uninstall) {
        Write-Host "`n=== Uninstalling AfterTone Plugin ===" -ForegroundColor Cyan
        $null = Stop-AfterTonePlugin

        if (Test-Path -LiteralPath $RunRegPath) {
            $existingRun = Get-ItemProperty -Path $RunRegPath -Name $RunValueName -ErrorAction SilentlyContinue
            if ($existingRun) {
                Remove-ItemProperty -Path $RunRegPath -Name $RunValueName -Force
                Write-Step "Removed Run on Startup registry entry" "PASS" "Green"
            }
        }

        if (Test-Path -LiteralPath $ShortcutPath) {
            Remove-Item -LiteralPath $ShortcutPath -Force
            Write-Step "Removed Start Menu shortcut" "PASS" "Green"
        }

        if (Test-Path -LiteralPath $InstallDir) {
            # Only remove files owned by aftertone-plugin so unrelated files (e.g. settings.json) are preserved.
            $ownedFiles = @($ExeName, "aftertone.ico", "commit.txt", "README.md", "LICENSE", "aftertone.log")
            foreach ($name in $ownedFiles) {
                $target = Join-Path $InstallDir $name
                if (Test-Path -LiteralPath $target) {
                    Remove-Item -LiteralPath $target -Force -ErrorAction Stop
                }
            }
            Get-ChildItem -LiteralPath $InstallDir -Filter "$ExeName*.old" -ErrorAction SilentlyContinue |
                Remove-Item -Force -ErrorAction SilentlyContinue

            $remainingFiles = Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue
            if (-not $remainingFiles) {
                Remove-Item -LiteralPath $InstallDir -Force
                Write-Step "Removed $InstallDir" "PASS" "Green"
            } else {
                Write-Step "Removed AfterTone Plugin files (preserved unrelated files in $InstallDir)" "PASS" "Green"
            }
        } else {
            Write-Step "$InstallDir not found (already removed)" "INFO" "Gray"
        }

        Write-Host "`nUninstall complete." -ForegroundColor Green
        if (-not $IsIexMode) { exit 0 }
        return
    }

    $TempRoot = $null
    $PrevBuildCommit = $env:AFTERTONE_BUILD_COMMIT
    $BackupExePath = $null
    $WasPreviouslyRunning = $false
    $EffectiveRef = if (-not [string]::IsNullOrWhiteSpace($Ref)) { $Ref.Trim() } else { $Branch }
    $IsPinnedRef = (-not [string]::IsNullOrWhiteSpace($Ref)) -and ($Ref.Trim() -ne "")

    try {
        Write-Host "`n=== AfterTone Plugin Requirement Check ===" -ForegroundColor Cyan

        # Step 1: Operating system and architecture validation
        if ($env:OS -ne "Windows_NT") {
            Stop-Install "This installer targets Windows (detected OS: $env:OS)."
        }
        $arch = $env:PROCESSOR_ARCHITECTURE
        $supportedArches = @("AMD64", "ARM64", "x86")
        if ($supportedArches -notcontains $arch) {
            Stop-Install "Unsupported Windows architecture: $arch (supported: $($supportedArches -join ', '))."
        }
        Write-Step "Operating System: Windows ($arch), Port: $Port" "PASS" "Green"

        if (-not $IsPinnedRef) {
            Write-Step "Installing from unpinned branch '$EffectiveRef'. Pass -Ref <commit-sha|tag> to pin." "WARN" "Yellow"
        } else {
            Write-Step "Pinned ref: $EffectiveRef" "INFO" "Cyan"
        }

        # Step 2: Refresh PATH while preserving existing process-specific entries
        Update-ProcessPath

        # Step 3: Prefer pre-built GitHub Release binary (no Rust/MSVC needed); fall back to source build if needed
        $RepoRoot = $PSScriptRoot
        $ManifestDir = Find-CargoManifestDir -RootDir $RepoRoot
        $CommitSha = $null
        $UsedPrebuiltRelease = $false
        $PrebuiltExe = $null
        $NeedsBuild = $false

        if (-not $ManifestDir) {
            $TempRoot = Join-Path $env:TEMP ("aftertone-plugin-install-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
            New-Item -ItemType Directory -Force -Path $TempRoot | Out-Null

            $tryPrebuilt = (-not $BuildFromSource) -and ($arch -eq "AMD64") -and (-not ($EffectiveRef -match '^[0-9a-fA-F]{40}$'))
            if ($tryPrebuilt) {
                $releaseTag = if ($IsPinnedRef) { $EffectiveRef } else { "" }
                $label = if ($releaseTag) { "release '$releaseTag'" } else { "latest pre-built release" }
                Write-Step "Remote/iex mode: checking $RepoUrl for $label..." "INFO" "Cyan"
                $release = Get-GitHubRelease -RepoUrl $RepoUrl -Tag $releaseTag
                if ($release) {
                    $dl = Save-PrebuiltRelease -Release $release -OutDir $TempRoot -BinaryName $ExeName -Sha256Override $Sha256
                    if ($dl -and $dl.Found) {
                        $UsedPrebuiltRelease = $true
                        $PrebuiltExe = $dl.ExePath
                        $CommitSha = $dl.Commit
                        $RepoRoot = $TempRoot
                        Write-Step "Verified pre-built release $($dl.Tag) (SHA-256: $($dl.Sha256.Substring(0, 12))...)" "PASS" "Green"
                    } elseif ($dl -and $dl.Error) {
                        Write-Step "$($dl.Error) Falling back to source build..." "WARN" "Yellow"
                    } else {
                        Write-Step "Release '$($release.tag_name)' has no $ExeName asset; falling back to source build..." "WARN" "Yellow"
                    }
                } else {
                    Write-Step "No pre-built GitHub Release found yet; falling back to source build..." "WARN" "Yellow"
                }
            } elseif ($BuildFromSource) {
                Write-Step "-BuildFromSource requested; skipping pre-built release download." "INFO" "Cyan"
            } elseif ($arch -ne "AMD64") {
                Write-Step "Pre-built releases currently target AMD64 (detected $arch); building from source..." "INFO" "Cyan"
            }
        }

        if (-not $UsedPrebuiltRelease -and -not $ManifestDir) {
            Write-Step "Fetching source from $RepoUrl ($EffectiveRef)..." "INFO" "Cyan"

            $fetched = $false
            $gitCmd = Get-Command "git" -ErrorAction SilentlyContinue
            if ($gitCmd -and -not ($EffectiveRef -match '^[0-9a-fA-F]{40}$')) {
                $cloneDir = Join-Path $TempRoot "repo"
                $gitCode = Invoke-NativeVisible "git" @("clone", "--depth", "1", "--branch", $EffectiveRef, "$RepoUrl.git", $cloneDir)
                if ($gitCode -eq 0) {
                    $ManifestDir = Find-CargoManifestDir -RootDir $cloneDir
                    if (-not $ManifestDir) {
                        Stop-Install "Repository cloned from $RepoUrl ($EffectiveRef), but Cargo.toml was not found at the root or one subdirectory deep."
                    }
                    $RepoRoot = $cloneDir
                    $fetched = $true
                } else {
                    Write-Step "git clone failed (exit code $gitCode); falling back to GitHub ZIP download..." "WARN" "Yellow"
                }
            }

            if (-not $fetched) {
                # Fetch exact commit SHA BEFORE downloading so ZIP contents match recorded commit.
                $CommitSha = Get-LatestCommitSha -RepoUrl $RepoUrl -GitRef $EffectiveRef
                $archiveRef = if ($CommitSha) { $CommitSha } else { $EffectiveRef }
                $zipUrl = "$RepoUrl/archive/$archiveRef.zip"
                $zipPath = Join-Path $TempRoot "source.zip"
                $extractDir = Join-Path $TempRoot "extracted"
                if (-not (Save-RemoteFile $zipUrl $zipPath)) {
                    Stop-Install "Failed to download source archive from $zipUrl"
                }
                Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force
                Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
                $extracted = Get-ChildItem -LiteralPath $extractDir -Directory | Select-Object -First 1
                if (-not $extracted) {
                    Stop-Install "Downloaded archive from $zipUrl extracted no directory."
                }
                $ManifestDir = Find-CargoManifestDir -RootDir $extracted.FullName
                if (-not $ManifestDir) {
                    Stop-Install "Downloaded archive from $zipUrl did not contain Cargo.toml at the root or one subdirectory deep."
                }
                $RepoRoot = $extracted.FullName
            }

            Write-Step "Source ready at $ManifestDir" "PASS" "Green"
        }

        # Step 4: Toolchain checks (only needed when building from source)
        if ($UsedPrebuiltRelease) {
            $builtExe = $PrebuiltExe
            $NeedsBuild = $false
            Write-Step "Skipping Rust / MSVC Build Tools (using pre-built release binary)." "PASS" "Green"
        } else {
            $targetDir = Resolve-CargoTargetDir -ManifestDir $ManifestDir
            $builtExe = Join-Path $targetDir "release\$ExeName"
            $NeedsBuild = (-not $SkipBuild) -or (-not (Test-Path -LiteralPath $builtExe))
        }

        if ($NeedsBuild) {
            # Install MSVC C++ Build Tools first so Rustup sees the linker immediately on fresh machines.
            if (-not (Test-MsvcBuildTools)) {
                Write-Step "MSVC C++ Build Tools (link.exe) not found. Installing automatically..." "WARN" "Yellow"
                $msvcResult = Install-MsvcBuildTools -DownloadDir $TempRoot
                if (-not $msvcResult.Available) {
                    if ($msvcResult.RebootRequired) {
                        Write-Host "Visual Studio Build Tools requested a restart before completing." -ForegroundColor Yellow
                        Stop-Install "MSVC C++ Build Tools installed, but a reboot is required. Restart Windows and re-run this installer."
                    }
                    Write-Host 'Install MSVC Build Tools manually via: winget install Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"' -ForegroundColor Yellow
                    Stop-Install "MSVC C++ Build Tools (link.exe) could not be installed automatically."
                }
            }
            Write-Step "MSVC Build Tools: available" "PASS" "Green"

            if (-not (Get-Command "cargo" -ErrorAction SilentlyContinue) -or -not (Get-Command "rustc" -ErrorAction SilentlyContinue)) {
                Write-Step "Rust toolchain (cargo / rustc) not found. Installing automatically..." "WARN" "Yellow"
                $null = Install-RustToolchain -Arch $arch -DownloadDir $TempRoot
            }
            if (-not (Get-Command "cargo" -ErrorAction SilentlyContinue) -or -not (Get-Command "rustc" -ErrorAction SilentlyContinue)) {
                Write-Host "Install Rust manually via: winget install Rustlang.Rustup (or https://rustup.rs/)" -ForegroundColor Yellow
                Stop-Install "Rust toolchain (cargo / rustc) could not be installed automatically."
            }
            $rustcRes = Invoke-NativeQuiet "rustc" @("--version")
            if (($rustcRes.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($rustcRes.Output)) -and (Get-Command "rustup" -ErrorAction SilentlyContinue)) {
                Write-Step "No default Rust toolchain configured. Running 'rustup default stable'..." "WARN" "Yellow"
                $null = Invoke-NativeVisible "rustup" @("default", "stable")
                $rustcRes = Invoke-NativeQuiet "rustc" @("--version")
            }
            if ($rustcRes.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($rustcRes.Output)) {
                Write-Host "Run: rustup default stable" -ForegroundColor Yellow
                Stop-Install "rustc --version failed (no default Rust toolchain configured)."
            }
            Write-Step "Rust toolchain: $($rustcRes.Output)" "PASS" "Green"
        } elseif (-not $UsedPrebuiltRelease) {
            Write-Step "Using existing binary: $builtExe" "PASS" "Green"
        }

        # Step 5: Check and auto-install yt-dlp (for YouTube fallback)
        $YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
        if (-not $YtDlpCmd) {
            Write-Step "yt-dlp not found on PATH (needed for YouTube fallback). Installing automatically..." "WARN" "Yellow"
            $null = Install-YtDlp
            $YtDlpCmd = Get-Command "yt-dlp" -ErrorAction SilentlyContinue
            if (-not $YtDlpCmd) {
                Write-Step "yt-dlp is still missing. JioSaavn 320kbps will work, but YouTube fallback requires yt-dlp on PATH." "WARN" "Yellow"
            }
        }
        if ($YtDlpCmd) {
            $ytRes = Invoke-NativeQuiet "yt-dlp" @("--version")
            Write-Step "yt-dlp: $($ytRes.Output) ($($YtDlpCmd.Source))" "PASS" "Green"
        }

        # Step 6: Resolve commit SHA for build metadata and health verification
        if (-not $UsedPrebuiltRelease -and -not $CommitSha -and (Test-Path -LiteralPath (Join-Path $RepoRoot ".git"))) {
            $gitShaRes = Invoke-NativeQuiet "git" @("-C", $RepoRoot, "rev-parse", "HEAD")
            if ($gitShaRes.ExitCode -eq 0 -and $gitShaRes.Output -match '^[0-9a-fA-F]{7,40}$') {
                $CommitSha = $gitShaRes.Output.Trim()
            }
        }
        if (-not $UsedPrebuiltRelease -and -not $CommitSha) {
            $CommitSha = Get-LatestCommitSha -RepoUrl $RepoUrl -GitRef $EffectiveRef
        }
        if ($CommitSha) {
            Write-Step "Tracking commit: $($CommitSha.Substring(0, 7))" "INFO" "Gray"
        }

        # Step 7: Build release binary (with 1 retry for transient Windows file locks)
        if ($NeedsBuild) {
            Write-Host "`n=== Building Release Binary ===" -ForegroundColor Cyan
            Push-Location -LiteralPath $ManifestDir
            try {
                $WasPreviouslyRunning = (Stop-AfterTonePlugin) -or $WasPreviouslyRunning
                if ($CommitSha) {
                    $env:AFTERTONE_BUILD_COMMIT = $CommitSha
                }
                $buildCode = Invoke-NativeVisible "cargo" @("build", "--release")
                if ($buildCode -ne 0) {
                    Write-Step "Build hit an error (exit code $buildCode); retrying once after brief pause..." "WARN" "Yellow"
                    Start-Sleep -Seconds 2
                    $buildCode = Invoke-NativeVisible "cargo" @("build", "--release")
                }
                if ($buildCode -ne 0) {
                    Stop-Install "cargo build --release failed (exit code $buildCode)." $buildCode
                }
            } finally {
                Pop-Location
            }
            $targetDir = Resolve-CargoTargetDir -ManifestDir $ManifestDir
            $builtExe = Join-Path $targetDir "release\$ExeName"
        }

        if (-not (Test-Path -LiteralPath $builtExe)) {
            Stop-Install "Release binary not found at $builtExe"
        }

        # Step 8: Detect existing version, update or install cleanly, back up exe + commit.txt
        $CommitFilePath = Join-Path $InstallDir "commit.txt"
        $BackupCommitPath = $null
        $srcHash = (Get-FileHash -LiteralPath $builtExe -Algorithm SHA256).Hash.ToLowerInvariant()
        $existingInstall = Get-InstalledPluginInfo -ExePath $InstalledExe -InstallRoot $InstallDir -TargetPort $Port
        $targetVersion = if ($UsedPrebuiltRelease -and $dl -and $dl.Tag) { $dl.Tag } else { "" }
        $targetLabel = Format-VersionLabel -Version $targetVersion -Commit $CommitSha
        $isUpgrade = ($null -ne $existingInstall)
        $alreadyUpToDate = $false

        if ($isUpgrade) {
            $installedLabel = Format-VersionLabel -Version $existingInstall.RunningVersion -Commit $existingInstall.Commit
            if ((Test-IsSameInstalledBinary -InstalledInfo $existingInstall -NewExeHash $srcHash) -and $existingInstall.RunningHealthy) {
                $alreadyUpToDate = $true
                Write-Host "`n=== Updating Files in $InstallDir ===" -ForegroundColor Cyan
                Write-Step "Already on latest binary ($installedLabel). Refreshing docs, icon, and shortcut..." "PASS" "Green"
                Update-InstalledAssets -RepoRoot $RepoRoot -ManifestDir $ManifestDir -InstallDir $InstallDir -InstalledIcon $InstalledIcon
                $healthInfo = Get-HealthResponse -Urls @("http://127.0.0.1:${Port}/healthz")
            } else {
                Write-Host "`n=== Updating AfterTone Plugin in $InstallDir ===" -ForegroundColor Cyan
                Write-Step "Existing install detected ($installedLabel) -> updating to $targetLabel (user settings preserved)..." "INFO" "Cyan"
            }
        } else {
            Write-Host "`n=== Installing to $InstallDir ===" -ForegroundColor Cyan
        }

        if (-not $alreadyUpToDate) {
            $WasPreviouslyRunning = (Stop-AfterTonePlugin) -or $WasPreviouslyRunning

            $portOwner = Get-PortOwner -TargetPort $Port
            if ($portOwner) {
                Stop-Install "Port $Port is already in use by '$($portOwner.Name)' (PID $($portOwner.Pid)). Stop that process or pass -Port <other-port>."
            }

            New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
            if (Test-Path -LiteralPath $CommitFilePath) {
                $BackupCommitPath = "$CommitFilePath.install.old"
                Copy-Item -LiteralPath $CommitFilePath -Destination $BackupCommitPath -Force -ErrorAction SilentlyContinue
            }
            $BackupExePath = Backup-AndCopyBinary -Source $builtExe -Destination $InstalledExe

            $dstHash = (Get-FileHash -LiteralPath $InstalledExe -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($srcHash -ne $dstHash) {
                Restore-PreviousCommitFile -BackupCommitPath $BackupCommitPath -CommitPath $CommitFilePath
                Restore-PreviousBinary -BackupPath $BackupExePath -Destination $InstalledExe -Restart:$WasPreviouslyRunning
                Stop-Install "Installed binary SHA-256 mismatch (expected $srcHash, got $dstHash)."
            }

            if (($NeedsBuild -or $UsedPrebuiltRelease) -and $CommitSha -and ($CommitSha -match '^[0-9a-fA-F]{7,40}$')) {
                Set-Content -LiteralPath $CommitFilePath -Value $CommitSha -Encoding Ascii -NoNewline
            }

            Update-InstalledAssets -RepoRoot $RepoRoot -ManifestDir $ManifestDir -InstallDir $InstallDir -InstalledIcon $InstalledIcon
            $verb = if ($isUpgrade) { "Updated" } else { "Installed" }
            Write-Step "$verb $InstalledExe (SHA-256: $($dstHash.Substring(0, 12).ToUpperInvariant())...)" "PASS" "Green"

            # Step 9: Launch & verify health check matches launched instance
            Write-Host "`n=== Starting Background Tray App ===" -ForegroundColor Cyan
            $launchArgs = if ($Port -ne 59876) { @("--port", "$Port") } else { @() }
            $startParams = @{
                FilePath         = $InstalledExe
                WorkingDirectory = $InstallDir
                PassThru         = $true
            }
            if ($launchArgs.Count -gt 0) {
                $startParams.ArgumentList = $launchArgs
            }
            $appProc = Start-Process @startParams

            $healthUrls = @("http://127.0.0.1:${Port}/healthz")
            $healthInfo = $null
            $ownerMatched = $false

            $expectedHealthCommit = if (($NeedsBuild -or $UsedPrebuiltRelease) -and $CommitSha -and ($CommitSha -match '^[0-9a-fA-F]{7,40}$')) { $CommitSha } else { "" }

            for ($i = 0; $i -lt 25; $i++) {
                Start-Sleep -Milliseconds 300
                $candidateHealth = Get-HealthResponse -Urls $healthUrls -ExpectedCommit $expectedHealthCommit
                if ($candidateHealth) {
                    $owner = Get-PortOwner -TargetPort $Port
                    $liveSameName = @(Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue)
                    if (($owner -and $owner.Pid -eq $appProc.Id) -or ($expectedHealthCommit -and $candidateHealth.commit) -or ($owner -and ($liveSameName.Id -contains $owner.Pid))) {
                        $healthInfo = $candidateHealth
                        $ownerMatched = $true
                        break
                    }
                }
                if ($appProc.HasExited) {
                    # Give a brief grace window in case the app detached/relaunched itself.
                    Start-Sleep -Milliseconds 700
                    $relaunchHealth = Get-HealthResponse -Urls $healthUrls -ExpectedCommit $expectedHealthCommit
                    $owner = Get-PortOwner -TargetPort $Port
                    $liveSameName = @(Get-Process -Name "aftertone-plugin" -ErrorAction SilentlyContinue)
                    if ($relaunchHealth -and $owner -and ($liveSameName.Id -contains $owner.Pid)) {
                        $healthInfo = $relaunchHealth
                        $ownerMatched = $true
                        break
                    }
                    Show-LogTail -Path $LogFilePath -Lines 20
                    Restore-PreviousCommitFile -BackupCommitPath $BackupCommitPath -CommitPath $CommitFilePath
                    Restore-PreviousBinary -BackupPath $BackupExePath -Destination $InstalledExe -Restart:$WasPreviouslyRunning
                    Stop-Install "AfterTone Plugin exited immediately (exit code $($appProc.ExitCode))."
                }
            }

            if (-not $healthInfo -or -not $ownerMatched) {
                try {
                    if (-not $appProc.HasExited) { Stop-Process -Id $appProc.Id -Force -ErrorAction SilentlyContinue }
                } catch { }
                Show-LogTail -Path $LogFilePath -Lines 20
                Restore-PreviousCommitFile -BackupCommitPath $BackupCommitPath -CommitPath $CommitFilePath
                Restore-PreviousBinary -BackupPath $BackupExePath -Destination $InstalledExe -Restart:$WasPreviouslyRunning
                Stop-Install "Health check failed on port $Port. Installation aborted and rolled back."
            }

            # Remove backups only after the new binary is verified healthy.
            if ($BackupExePath -and (Test-Path -LiteralPath $BackupExePath)) {
                Remove-Item -LiteralPath $BackupExePath -Force -ErrorAction SilentlyContinue
            }
            if ($BackupCommitPath -and (Test-Path -LiteralPath $BackupCommitPath)) {
                Remove-Item -LiteralPath $BackupCommitPath -Force -ErrorAction SilentlyContinue
            }

            $shortCommit = if ($healthInfo.commit -and $healthInfo.commit.Length -ge 7) { $healthInfo.commit.Substring(0, 7) } else { "unknown" }
            $doneMsg = if ($isUpgrade) { "Updated and verified healthy (commit $shortCommit)!" } else { "Background tray server is running and healthy (commit $shortCommit)!" }
            Write-Step $doneMsg "PASS" "Green"
        }

        $shownHost = if ($healthInfo -and $healthInfo.host) { $healthInfo.host } else { "127.0.0.1:${Port}" }

        # Step 10: Create Start Menu shortcut (only after health check passes)
        try {
            $wsh = New-Object -ComObject WScript.Shell
            $sc = $wsh.CreateShortcut($ShortcutPath)
            $sc.TargetPath = $InstalledExe
            $sc.WorkingDirectory = $InstallDir
            $sc.Description = "AfterTone BitChord Addon"
            if ($Port -ne 59876) {
                $sc.Arguments = "--port $Port"
            }
            if (Test-Path -LiteralPath $InstalledIcon) {
                $sc.IconLocation = "$InstalledIcon,0"
            }
            $sc.Save()
            Write-Step "Created Start Menu shortcut: $ShortcutPath" "PASS" "Green"
        } catch {
            Write-Step "Could not create Start Menu shortcut: $_" "WARN" "Yellow"
        }

        # Step 11: Optional Run on Startup (only after health check passes)
        if ($Startup) {
            New-Item -Path $RunRegPath -Force | Out-Null
            $runValue = if ($Port -ne 59876) { "`"$InstalledExe`" --port $Port" } else { "`"$InstalledExe`"" }
            Set-ItemProperty -Path $RunRegPath -Name $RunValueName -Value $runValue
            Write-Step "Enabled Run on Startup in HKCU Run registry" "PASS" "Green"
        }

        Write-Host "`nBitChord Addon Manifest URL:" -ForegroundColor Cyan
        Write-Host "  http://${shownHost}/manifest.json" -ForegroundColor White
        if ($healthInfo -and $healthInfo.tailscale_host) {
            Write-Host "  http://$($healthInfo.tailscale_host)/manifest.json  (Tailscale)" -ForegroundColor White
        }
        Write-Host "`nTip: Right-click or left-click the AfterTone icon in Windows hidden app icons to Copy URLs, toggle 'Enable Tailscale Access', 'Run on Startup', or open 'Updates'." -ForegroundColor Gray
    } finally {
        if ($null -eq $PrevBuildCommit) {
            Remove-Item Env:AFTERTONE_BUILD_COMMIT -ErrorAction SilentlyContinue
        } else {
            $env:AFTERTONE_BUILD_COMMIT = $PrevBuildCommit
        }
        if ($TempRoot -and (Test-Path -LiteralPath $TempRoot)) {
            Remove-Item -LiteralPath $TempRoot -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($env:AFTERTONE_INSTALL_DOTSOURCE -ne "1") {
    Invoke-AfterToneInstall
}
