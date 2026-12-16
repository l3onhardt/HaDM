<#
.SYNOPSIS
    Registers or unregisters the PDM Native Messaging Host (`com.pdm.native_host`) for Chrome, Edge, and Chromium under HKCU.
.EXAMPLE
    .\register-native-host.ps1 -BinaryPath "E:\PDM\target\compact\pdm-native-host.exe" -ExtensionId "abcdefghijklmnopabcdefghijklmnop"
.EXAMPLE
    .\register-native-host.ps1 -Unregister
#>
param(
    [string]$BinaryPath,
    [string[]]$ExtensionId = @(),
    [switch]$Unregister
)

$ErrorActionPreference = 'Stop'
$HostName = 'com.pdm.native_host'
$ManifestDir = Join-Path $env:LOCALAPPDATA 'PDM\NativeMessaging'
$ManifestPath = Join-Path $ManifestDir "$HostName.json"

$RegKeys = @(
    "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Chromium\NativeMessagingHosts\$HostName"
)

if ($Unregister) {
    foreach ($k in $RegKeys) {
        if (Test-Path $k) {
            Remove-Item -Path $k -Force
            Write-Host "Removed registry key: $k"
        }
    }
    if (Test-Path $ManifestPath) {
        Remove-Item -Path $ManifestPath -Force
        Write-Host "Removed manifest: $ManifestPath"
    }
    exit 0
}

if (-not $BinaryPath) {
    throw "Specify -BinaryPath pointing to pdm-native-host.exe"
}
$ResolvedBin = (Resolve-Path $BinaryPath).Path
if ($ExtensionId.Count -eq 0) {
    throw "Specify at least one 32-character lowercase [a-p] Chrome/Edge -ExtensionId"
}

$Origins = @()
foreach ($id in $ExtensionId) {
    $clean = $id.Trim().ToLowerInvariant()
    if ($clean -notmatch '^[a-p]{32}$') {
        throw "Invalid Chromium extension ID '$id' (must be 32 chars in a..p)"
    }
    $Origins += "chrome-extension://$clean/"
}

New-Item -ItemType Directory -Path $ManifestDir -Force | Out-Null

$ManifestObj = [ordered]@{
    name            = $HostName
    description     = '哈DM (哈基米 Download Manager) Native Messaging Host'
    path            = $ResolvedBin
    type            = 'stdio'
    allowed_origins = $Origins
}
$ManifestJson = $ManifestObj | ConvertTo-Json -Depth 4
[System.IO.File]::WriteAllText($ManifestPath, $ManifestJson, [System.Text.UTF8Encoding]::new($false))
Write-Host "Wrote Native Messaging manifest: $ManifestPath"

foreach ($k in $RegKeys) {
    New-Item -Path $k -Force | Out-Null
    Set-ItemProperty -Path $k -Name '(default)' -Value $ManifestPath
    Write-Host "Registered: $k -> $ManifestPath"
}
