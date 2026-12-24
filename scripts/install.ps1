#requires -Version 5.1
<#
.SYNOPSIS
    Installs Winwright for the current user from GitHub Releases.
.DESCRIPTION
    Supports direct execution and `irm https://raw.githubusercontent.com/Nexace/Winwright/main/scripts/install.ps1 | iex`.
    Environment overrides (useful with `irm | iex`):
      WINWRIGHT_VERSION      Release version or tag (e.g. "1.1.0" or "v1.1.0"). Default: latest.
      WINWRIGHT_INSTALL_DIR  Destination folder. Default: %LOCALAPPDATA%\Winwright\bin.
#>
param(
    [string]$Version = $env:WINWRIGHT_VERSION,
    [string]$InstallDir = $env:WINWRIGHT_INSTALL_DIR
)

$ErrorActionPreference = 'Stop'

# Ensure TLS 1.2 on Windows PowerShell 5.1.
if ($PSVersionTable.PSEdition -ne 'Core') {
    [Net.ServicePointManager]::SecurityProtocol = `
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
}

$Repo = 'Nexace/Winwright'
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw 'LOCALAPPDATA is not set; pass -InstallDir or set WINWRIGHT_INSTALL_DIR.'
    }
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Winwright\bin'
}

function Get-WinwrightArch {
    # Prefer OSArchitecture so x64 PowerShell running under ARM64 emulation still installs arm64.
    try {
        $osArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
        if ($osArch -eq 'arm64') { return 'arm64' }
        if ($osArch -eq 'x64') { return 'x64' }
    } catch {
        # Older .NET Framework under Windows PowerShell 5.1 may not expose RuntimeInformation.
    }
    $raw = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    switch ($raw.ToUpperInvariant()) {
        'ARM64' { return 'arm64' }
        'AMD64' { return 'x64' }
        default { throw "Unsupported Windows architecture: $raw (only x64 and arm64 are supported)." }
    }
}

function Broadcast-EnvironmentChange {
    try {
        $signature = @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(
    IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
        $type = Add-Type -MemberDefinition $signature -Name 'WinwrightEnvNotify' -Namespace 'Winwright' -PassThru -ErrorAction Stop
        [UIntPtr]$result = [UIntPtr]::Zero
        [void]$type::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 2000, [ref]$result)
    } catch {
        # Non-fatal: new terminals still pick up the updated user PATH.
    }
}

function Add-ToUserPath([string]$Dir) {
    $normalized = $Dir.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if (-not [string]::IsNullOrEmpty($current)) {
        $entries = $current.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $exists = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\').Equals($normalized, [StringComparison]::OrdinalIgnoreCase)) {
            $exists = $true
            break
        }
    }
    if (-not $exists) {
        $updated = if ([string]::IsNullOrEmpty($current)) { $normalized } else { "$($current.TrimEnd(';'));$normalized" }
        [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
        Broadcast-EnvironmentChange
        Write-Host "Added $normalized to your user PATH."
    } else {
        Write-Host "$normalized is already on your user PATH."
    }
    # Make `winwright` available immediately in the current shell.
    if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\').Equals($normalized, [StringComparison]::OrdinalIgnoreCase) })) {
        $env:Path = "$normalized;$env:Path"
    }
}

$arch = Get-WinwrightArch
$headers = @{ 'User-Agent' = 'winwright-installer' }
if ([string]::IsNullOrWhiteSpace($Version)) {
    Write-Host "Fetching latest release metadata from $Repo..."
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
    $tag = $release.tag_name
} else {
    $tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
    Write-Host "Fetching release $tag metadata from $Repo..."
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/tags/$tag" -Headers $headers
}

$assetBase = "winwright-$tag-windows-$arch"
$zipName = "$assetBase.zip"
$shaName = "$zipName.sha256"

$zipAsset = $release.assets | Where-Object { $_.name -eq $zipName } | Select-Object -First 1
$shaAsset = $release.assets | Where-Object { $_.name -eq $shaName } | Select-Object -First 1
if (-not $zipAsset) {
    throw "Release $tag does not include $zipName."
}
if (-not $shaAsset) {
    throw "Release $tag does not include $shaName; refusing to install without SHA-256 verification."
}

$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("winwright-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

try {
    $zipPath = Join-Path $tempDir $zipName
    $shaPath = Join-Path $tempDir $shaName
    $extractDir = Join-Path $tempDir 'extract'

    Write-Host "Downloading $zipName..."
    Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipPath -Headers $headers -UseBasicParsing
    Invoke-WebRequest -Uri $shaAsset.browser_download_url -OutFile $shaPath -Headers $headers -UseBasicParsing

    $expectedLine = (Get-Content -Path $shaPath -Raw).Trim()
    if (-not $expectedLine) {
        throw "Empty checksum file: $shaName"
    }
    $expectedHash = ($expectedLine -split '\s+')[0].ToLowerInvariant()
    if ($expectedHash -notmatch '^[0-9a-f]{64}$') {
        throw "Invalid SHA-256 checksum format in ${shaName}: '$expectedLine'"
    }
    $actualHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA-256 mismatch for $zipName! Expected $expectedHash, got $actualHash."
    }
    Write-Host "SHA-256 verified ($actualHash)."

    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $exeSource = Join-Path (Join-Path $extractDir $assetBase) 'winwright.exe'
    if (-not (Test-Path $exeSource)) {
        $found = Get-ChildItem -Path $extractDir -Filter 'winwright.exe' -Recurse | Select-Object -First 1
        if (-not $found) {
            throw "winwright.exe not found inside $zipName."
        }
        $exeSource = $found.FullName
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $exeDest = Join-Path $InstallDir 'winwright.exe'
    Copy-Item -Path $exeSource -Destination $exeDest -Force
    Add-ToUserPath $InstallDir

    Write-Host ""
    Write-Host "Installed Winwright $tag ($arch) to $exeDest"
    Write-Host "Next steps:"
    Write-Host "  1. Run 'winwright doctor' to verify OS, DPI, UI Automation, WGC, OCR, and MCP setup."
    Write-Host "  2. Run 'winwright setup' to register Winwright with your AI apps."
    Write-Host "     (Note: 'winwright setup' copies winwright.exe to %LOCALAPPDATA%\Programs\Winwright.)"
} finally {
    if (Test-Path $tempDir) {
        Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
