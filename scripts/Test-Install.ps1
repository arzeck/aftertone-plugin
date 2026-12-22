<#
.SYNOPSIS
    Unit tests for install.ps1 helper functions (plain assertions, works on PS 5.1 and PS 7).
#>
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$InstallerPath = Join-Path $RepoRoot "install.ps1"

$env:AFTERTONE_INSTALL_DOTSOURCE = "1"
try {
    . $InstallerPath
} finally {
    Remove-Item Env:AFTERTONE_INSTALL_DOTSOURCE -ErrorAction SilentlyContinue
}

$script:Passed = 0
$script:Failed = 0

function Assert-True([bool]$Condition, [string]$Name) {
    if ($Condition) {
        Write-Host "[PASS] $Name" -ForegroundColor Green
        $script:Passed++
    } else {
        Write-Host "[FAIL] $Name" -ForegroundColor Red
        $script:Failed++
    }
}

function Assert-Equal($Actual, $Expected, [string]$Name) {
    if ($Actual -eq $Expected) {
        Write-Host "[PASS] $Name" -ForegroundColor Green
        $script:Passed++
    } else {
        Write-Host "[FAIL] $Name (expected='$Expected', actual='$Actual')" -ForegroundColor Red
        $script:Failed++
    }
}

function Assert-Throws([scriptblock]$Action, [string]$Name) {
    $threw = $false
    try {
        & $Action
    } catch {
        $threw = $true
    }
    Assert-True $threw $Name
}

$TempDir = Join-Path $env:TEMP ("aftertone-test-install-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

try {
    # 1. Port validation
    Assert-Equal (Resolve-InstallPort 0 "") 59876 "Default port is 59876"
    Assert-Equal (Resolve-InstallPort 0 "8080") 8080 "Env port 8080 used when -Port omitted"
    Assert-Equal (Resolve-InstallPort 9090 "8080") 9090 "Explicit -Port overrides env port"
    Assert-Throws { $null = Resolve-InstallPort -1 "" } "Rejects negative port"
    Assert-Throws { $null = Resolve-InstallPort 65536 "" } "Rejects port > 65535"
    Assert-Throws { $null = Resolve-InstallPort 0 "abc" } "Rejects non-numeric AFTERTONE_PLUGIN_PORT"

    # 2. Target-dir resolution (real repo + CARGO_TARGET_DIR override)
    $realTarget = Resolve-CargoTargetDir -ManifestDir $RepoRoot
    Assert-True (-not [string]::IsNullOrWhiteSpace($realTarget)) "Resolve-CargoTargetDir returns non-empty path"
    $customTarget = Join-Path $TempDir "custom-target"
    $prevTarget = $env:CARGO_TARGET_DIR
    try {
        $env:CARGO_TARGET_DIR = $customTarget
        $resolvedCustom = Resolve-CargoTargetDir -ManifestDir $RepoRoot
        Assert-Equal ([System.IO.Path]::GetFullPath($resolvedCustom)) ([System.IO.Path]::GetFullPath($customTarget)) "CARGO_TARGET_DIR override respected"
    } finally {
        if ($null -eq $prevTarget) {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $prevTarget
        }
    }

    # 3. Cargo.toml discovery (root and one level deep)
    $nestedRepo = Join-Path $TempDir "nested"
    $nestedEngine = Join-Path $nestedRepo "engine"
    New-Item -ItemType Directory -Force -Path $nestedEngine | Out-Null
    Set-Content -LiteralPath (Join-Path $nestedEngine "Cargo.toml") -Value "[package]`nname='demo'`n" -Encoding Ascii
    Assert-Equal (Find-CargoManifestDir $RepoRoot) $RepoRoot "Finds Cargo.toml at repo root"
    Assert-Equal (Find-CargoManifestDir $nestedRepo) $nestedEngine "Finds Cargo.toml one subdirectory deep"
    $emptyDir = Join-Path $TempDir "empty"
    New-Item -ItemType Directory -Force -Path $emptyDir | Out-Null
    Assert-True ($null -eq (Find-CargoManifestDir $emptyDir)) "Returns null when Cargo.toml missing"

    # 4. Health-check payload parsing
    $validPayload = '{"ok":true,"host":"127.0.0.1:59876","tailscale":false,"commit":"abcdef1234567"}' | ConvertFrom-Json
    Assert-True (Test-HealthPayload -Payload $validPayload) "Valid /healthz accepted"
    Assert-True (Test-HealthPayload -Payload $validPayload -ExpectedCommit "abcdef1234567") "Matching commit accepted"
    Assert-True (-not (Test-HealthPayload -Payload $validPayload -ExpectedCommit "9999999999999")) "Mismatched commit rejected"
    $badOk = '{"ok":false,"host":"127.0.0.1:59876"}' | ConvertFrom-Json
    Assert-True (-not (Test-HealthPayload -Payload $badOk)) "ok=false rejected"
    $noHost = '{"ok":true}' | ConvertFrom-Json
    Assert-True (-not (Test-HealthPayload -Payload $noHost)) "Missing host rejected"

    # 5. Invoke-NativeVisible returns only [int] exit code (no stdout leak)
    $ret = Invoke-NativeVisible "cmd.exe" @("/c", "echo installer-stdout-check")
    Assert-True ($ret -is [int]) "Invoke-NativeVisible returns [int]"
    Assert-Equal $ret 0 "Invoke-NativeVisible exit code is 0"

    # 6. Rollback restores previous executable bytes
    $installed = Join-Path $TempDir "aftertone-plugin.exe"
    $newBin = Join-Path $TempDir "new-aftertone-plugin.exe"
    Set-Content -LiteralPath $installed -Value "OLD_BINARY" -Encoding Ascii -NoNewline
    Set-Content -LiteralPath $newBin -Value "NEW_BROKEN_BINARY" -Encoding Ascii -NoNewline
    $backup = Backup-AndCopyBinary -Source $newBin -Destination $installed
    Assert-True ($null -ne $backup -and (Test-Path -LiteralPath $backup)) "Backup created before overwrite"
    Assert-Equal (Get-Content -LiteralPath $installed -Raw) "NEW_BROKEN_BINARY" "New binary copied in place"
    Restore-PreviousBinary -BackupPath $backup -Destination $installed
    Assert-Equal (Get-Content -LiteralPath $installed -Raw) "OLD_BINARY" "Rollback restored previous binary"
    Assert-True (-not (Test-Path -LiteralPath $backup)) "Backup moved back on rollback"

    # 7. Update-ProcessPath preserves process-specific entries and deduplicates
    $prevPath = $env:Path
    $customBin = Join-Path $TempDir "proc-only-bin"
    try {
        $env:Path = "$customBin;$customBin;$prevPath"
        Update-ProcessPath
        $parts = $env:Path -split ";"
        $matches = @($parts | Where-Object { $_ -ieq $customBin })
        Assert-Equal $matches.Count 1 "Update-ProcessPath preserves custom entry once (deduplicated)"
    } finally {
        $env:Path = $prevPath
    }

    # 8. Rustup installer URL matches architecture
    Assert-Equal (Get-RustupInitUrl "AMD64") "https://win.rustup.rs/x86_64" "Get-RustupInitUrl AMD64"
    Assert-Equal (Get-RustupInitUrl "ARM64") "https://win.rustup.rs/aarch64" "Get-RustupInitUrl ARM64"
    Assert-Equal (Get-RustupInitUrl "x86") "https://win.rustup.rs/i686" "Get-RustupInitUrl x86"

    # 9. SHA-256 checksum file parsing
    $validHash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    $otherHash = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
    Assert-Equal (Find-Sha256InChecksumFile "$validHash  aftertone-plugin.exe`n" "aftertone-plugin.exe") $validHash "Parses standard sha256 line"
    Assert-Equal (Find-Sha256InChecksumFile "$validHash *dist/aftertone-plugin.exe`n" "aftertone-plugin.exe") $validHash "Parses binary-mode sha256 line with path"
    Assert-Equal (Find-Sha256InChecksumFile "$validHash" "aftertone-plugin.exe") $validHash "Parses bare single-line sha256"
    Assert-Equal (Find-Sha256InChecksumFile "$otherHash  other.exe`n$validHash  aftertone-plugin.exe`n" "aftertone-plugin.exe") $validHash "Selects matching entry from SHA256SUMS"
    Assert-True ($null -eq (Find-Sha256InChecksumFile "$otherHash  other.exe`n" "aftertone-plugin.exe")) "Returns null when filename missing from SHA256SUMS"
    Assert-True ($null -eq (Find-Sha256InChecksumFile "not-a-hash  aftertone-plugin.exe" "aftertone-plugin.exe")) "Rejects invalid hash"

    # 10. Upgrade / existing-install helpers
    Assert-True (Test-IsSameInstalledBinary ([PSCustomObject]@{ Sha256 = $validHash }) $validHash.ToUpperInvariant()) "Same SHA-256 detected (case-insensitive)"
    Assert-True (-not (Test-IsSameInstalledBinary ([PSCustomObject]@{ Sha256 = $validHash }) $otherHash)) "Different SHA-256 triggers update"
    Assert-True (-not (Test-IsSameInstalledBinary $null $validHash)) "Null existing install triggers fresh install"
    Assert-Equal (Format-VersionLabel "1.1.0" "e354d14425a67") "v1.1.0, commit e354d14" "Format-VersionLabel with version and commit"
    Assert-Equal (Format-VersionLabel "v1.2.0" "") "v1.2.0" "Format-VersionLabel with v-prefixed version only"
    Assert-Equal (Format-VersionLabel "" "2b91270abcdef") "commit 2b91270" "Format-VersionLabel with commit only"

    $commitRollbackDir = Join-Path $TempDir "commit-rollback"
    New-Item -ItemType Directory -Force -Path $commitRollbackDir | Out-Null
    $commitPath = Join-Path $commitRollbackDir "commit.txt"
    $commitBak = Join-Path $commitRollbackDir "commit.txt.install.old"
    Set-Content -LiteralPath $commitBak -Value "oldcommit" -Encoding Ascii -NoNewline
    Set-Content -LiteralPath $commitPath -Value "newcommit" -Encoding Ascii -NoNewline
    Restore-PreviousCommitFile -BackupCommitPath $commitBak -CommitPath $commitPath
    Assert-Equal (Get-Content -LiteralPath $commitPath -Raw) "oldcommit" "Restore-PreviousCommitFile restores old commit"
    Assert-True (-not (Test-Path -LiteralPath $commitBak)) "Backup commit file removed after rollback"

    $assetSrc = Join-Path $TempDir "asset-src"
    $assetDst = Join-Path $TempDir "asset-dst"
    New-Item -ItemType Directory -Force -Path $assetSrc | Out-Null
    New-Item -ItemType Directory -Force -Path $assetDst | Out-Null
    Set-Content -LiteralPath (Join-Path $assetSrc "README.md") -Value "NEW_README" -Encoding Ascii -NoNewline
    Set-Content -LiteralPath (Join-Path $assetSrc "aftertone.ico") -Value "NEW_ICO" -Encoding Ascii -NoNewline
    Set-Content -LiteralPath (Join-Path $assetDst "aftertone-plugin.json") -Value '{"tailscale_enabled":true}' -Encoding Ascii -NoNewline
    Update-InstalledAssets -RepoRoot $assetSrc -ManifestDir "" -InstallDir $assetDst -InstalledIcon (Join-Path $assetDst "aftertone.ico")
    Assert-Equal (Get-Content -LiteralPath (Join-Path $assetDst "README.md") -Raw) "NEW_README" "Update-InstalledAssets updates README.md"
    Assert-Equal (Get-Content -LiteralPath (Join-Path $assetDst "aftertone.ico") -Raw) "NEW_ICO" "Update-InstalledAssets updates aftertone.ico"
    Assert-Equal (Get-Content -LiteralPath (Join-Path $assetDst "aftertone-plugin.json") -Raw) '{"tailscale_enabled":true}' "Update-InstalledAssets preserves aftertone-plugin.json"
} finally {
    if (Test-Path -LiteralPath $TempDir) {
        Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host "`nSummary: $script:Passed passed, $script:Failed failed" -ForegroundColor Cyan
if ($script:Failed -gt 0) {
    exit 1
}
