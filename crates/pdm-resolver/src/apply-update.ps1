# Windows PowerShell 5.1. Paths arrive as arguments, never as script text.
param([int]$DaemonId, [string]$InstallDir, [string]$Source, [string]$Expected, [string]$Marker)
$ErrorActionPreference = 'Stop'
$portable = [IO.Directory]::Exists($Source)
$log = Join-Path $PSScriptRoot 'apply-error.log'
$ui = Join-Path $InstallDir 'pdm-ui.exe'
$changed = [Collections.ArrayList]::new()
$work = Join-Path $InstallDir ('.hadm-update-' + [guid]::NewGuid().ToString('N'))
$backup = Join-Path $work 'backup'
$canRestart = $false
$keepBackup = $false

function Invoke-WithRetry([scriptblock]$Action) {
    for ($attempt = 0; ; $attempt++) {
        try { & $Action; return }
        catch {
            if ($attempt -ge 24) { throw }
            Start-Sleep -Milliseconds 200
        }
    }
}
function Get-StreamDigest([IO.Stream]$Stream) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash($Stream)).Replace('-', '') }
    finally { $sha.Dispose() }
}
function Test-AppRunning {
    if (Get-Process -Id $DaemonId -ErrorAction SilentlyContinue) { return $true }
    foreach ($proc in (Get-Process -Name pdm-ui,pdm-transfer,pdm-daemon -ErrorAction SilentlyContinue)) {
        if ($proc.Path -and [IO.Path]::GetDirectoryName($proc.Path) -eq $InstallDir) { return $true }
    }
    return $false
}
function Start-App {
    Start-Process -FilePath $ui -WorkingDirectory $InstallDir
}
function Install-Portable {
    $manifest = Join-Path $Source 'manifest.json'
    $bytes = [IO.File]::ReadAllBytes($manifest)
    $hash = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($bytes)).Replace('-', '')
    if ($hash -ne $Expected) { throw 'Invalid portable manifest' }
    $items = [Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json
    [void][IO.Directory]::CreateDirectory($backup)
    $names = [Collections.ArrayList]::new()
    # Copy only verified archive entries to the destination volume before touching live files.
    foreach ($item in $items) {
        $dest = Join-Path $work $item.path
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest))
        Invoke-WithRetry { [IO.File]::Copy((Join-Path $Source $item.path), $dest, $true) }
        $stream = [IO.File]::OpenRead($dest)
        try {
            if ((Get-StreamDigest $stream) -ne $item.hash) { throw 'Portable file changed' }
        } finally { $stream.Dispose() }
        $name = $item.path.Split('/')[0]
        if (-not $names.Contains($name)) { [void]$names.Add($name) }
    }
    foreach ($name in $names) {
        $from = Join-Path $work $name
        $to = Join-Path $InstallDir $name
        $old = Join-Path $backup $name
        if ($name -eq 'browser-extension') {
            if ([IO.Directory]::Exists($to)) { Invoke-WithRetry { [IO.Directory]::Move($to, $old) } }
            [void]$changed.Add($name)
            Invoke-WithRetry { [IO.Directory]::Move($from, $to) }
        } else {
            if ([IO.File]::Exists($to)) {
                Invoke-WithRetry { [IO.File]::Replace($from, $to, $old) }
            } else {
                Invoke-WithRetry { [IO.File]::Move($from, $to) }
            }
            [void]$changed.Add($name)
        }
    }
    $register = Start-Process -FilePath (Join-Path $InstallDir 'pdm-daemon.exe') -ArgumentList '--register-browsers' -WorkingDirectory $InstallDir -WindowStyle Hidden -Wait -PassThru
    if ($register.ExitCode -ne 0) { throw 'Browser registration failed' }
    Start-App
}
function Restore-Portable {
    $changed.Reverse()
    foreach ($name in $changed) {
        $to = Join-Path $InstallDir $name
        $old = Join-Path $backup $name
        try {
            if ($name -eq 'browser-extension') {
                if ([IO.Directory]::Exists($to)) { Invoke-WithRetry { [IO.Directory]::Move($to, (Join-Path $work $name)) } }
                if ([IO.Directory]::Exists($old)) { Invoke-WithRetry { [IO.Directory]::Move($old, $to) } }
            } elseif ([IO.File]::Exists($old)) {
                Invoke-WithRetry { [IO.File]::Replace($old, $to, (Join-Path $work $name)) }
            } else {
                Invoke-WithRetry { [IO.File]::Move($to, (Join-Path $work $name)) }
            }
        } catch {
            $script:keepBackup = $true
            Add-Content -LiteralPath $log -Value "Restore $name from $backup failed. $_"
        }
    }
}
try {
    [IO.File]::WriteAllText($Marker, 'ready')
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    while (Test-AppRunning) {
        if ([DateTime]::UtcNow -ge $deadline) { throw 'Timed out waiting for HaDM to exit' }
        Start-Sleep -Milliseconds 150
    }
    $canRestart = $true
    if ($portable) {
        Install-Portable
    } else {
        $lock = [IO.File]::Open($Source, 'Open', 'Read', 'Read')
        try {
            if ((Get-StreamDigest $lock) -ne $Expected) { throw 'Installer changed' }
            $arguments = '/SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /DIR="' + $InstallDir + '"'
            # Wait only for Setup. The relaunched UI can outlive it.
            $setup = Start-Process -FilePath $Source -ArgumentList $arguments -PassThru
            $setup.WaitForExit()
            if ($setup.ExitCode -ne 0) { throw "Installer exited with $($setup.ExitCode)" }
        } finally { $lock.Dispose() }
    }
} catch {
    $failure = $_
    if ($changed.Count) { Restore-Portable }
    Add-Content -LiteralPath $log -Value "$(Get-Date -Format o) $failure"
    if ($canRestart -and -not $keepBackup) { Start-App }
    exit 1
} finally {
    if (-not $keepBackup -and [IO.Directory]::Exists($work)) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}
