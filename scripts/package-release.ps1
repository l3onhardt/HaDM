<#
.SYNOPSIS
    Assembles the portable Windows x64 哈DM (哈基米 Download Manager) v1.1.2 release directory (including signed CRX3,
    localized MV3 extension, one-click Install-PDM.bat, and optional Inno Setup EXE) and ZIP archive.
    By default runs in clean isolated staging without stopping live PDM processes unless -ForceStop is passed.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File E:\PDM\scripts\package-release.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File E:\PDM\scripts\package-release.ps1 -DeployAndRegister -ForceStop
#>
param(
    [ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version = '1.1.2',
    [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot),
    [switch]$InstallerOnly,
    [switch]$DeployAndRegister,
    [switch]$ForceStop
)

$ErrorActionPreference = 'Stop'

$BundleName      = "HaDM-v$Version-win64"
$DistRoot        = Join-Path $RepoRoot 'dist'
$BundleDir       = Join-Path $DistRoot $BundleName
$ZipPath         = Join-Path $DistRoot "$BundleName.zip"
$IssPath         = Join-Path $PSScriptRoot 'pdm-setup.iss'
$InstallBatSrc   = Join-Path $PSScriptRoot 'Install-PDM.bat'
$FixedExtId      = 'ggajagfongigbcheckdcldgcbbffgenc'

function Build-Installer([string]$SourceDir) {
    $Compiler = Join-Path $RepoRoot 'target\inno643\tools\ISCC.exe'
    $SetupName = "HaDM-$Version-Setup-x64"
    & $Compiler /Qp "/DSourceBundleDir=$SourceDir" "/DMyAppVersion=$Version" "/F$SetupName" "/O$StageParent" $IssPath
    if ($LASTEXITCODE -ne 0) { throw "ISCC failed ($LASTEXITCODE)" }
    $Result = Join-Path $DistRoot "$SetupName.exe"
    Copy-Item -LiteralPath (Join-Path $StageParent "$SetupName.exe") -Destination $Result -Force
    $Hash = (Get-FileHash -LiteralPath $Result -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$Result.sha256" -Value "$Hash  $SetupName.exe" -Encoding ascii
    Write-Host "$Result  SHA256 $Hash"
}

$RequiredExes = [ordered]@{
    'pdm-ui.exe'          = Join-Path $RepoRoot 'apps\pdm-ui\src-tauri\target\release\pdm-ui.exe'
    'pdm-daemon.exe'      = Join-Path $RepoRoot 'target\release\pdm-daemon.exe'
    'pdm-transfer.exe'    = Join-Path $RepoRoot 'target\release\pdm-transfer.exe'
    'pdm-cli.exe'         = Join-Path $RepoRoot 'target\release\pdm-cli.exe'
    'pdm-native-host.exe' = Join-Path $RepoRoot 'target\compact\pdm-native-host.exe'
}
$ExtDistDir = Join-Path $RepoRoot 'extensions\pdm-browser\dist'
$CrxSrcPath = Join-Path $RepoRoot 'extensions\pdm-browser\pdm-browser.crx'

# 1. Verify all source build artifacts exist
foreach ($entry in $RequiredExes.GetEnumerator()) {
    if (-not (Test-Path -LiteralPath $entry.Value -PathType Leaf)) {
        throw "Missing required binary '$($entry.Key)' at: $($entry.Value)"
    }
}
if (-not (Test-Path -LiteralPath (Join-Path $ExtDistDir 'manifest.json') -PathType Leaf)) {
    throw "Missing built browser extension at: $ExtDistDir"
}
foreach ($locale in @('zh_CN', 'en')) {
    $localeMsg = Join-Path $ExtDistDir "_locales\$locale\messages.json"
    if (-not (Test-Path -LiteralPath $localeMsg -PathType Leaf)) {
        throw "Missing localized extension messages at: $localeMsg"
    }
}
$IncludeCrx = Test-Path -LiteralPath (Join-Path $RepoRoot 'extensions\pdm-browser\keys\pdm-ext-dev.pem') -PathType Leaf
if ($IncludeCrx -and !(Test-Path -LiteralPath $CrxSrcPath -PathType Leaf)) {
    throw 'Build the signed browser extension before packaging.'
}
if (-not (Test-Path -LiteralPath $InstallBatSrc -PathType Leaf)) {
    throw "Missing one-click setup script at: $InstallBatSrc"
}

$NativeHostLen = (Get-Item -LiteralPath $RequiredExes['pdm-native-host.exe']).Length
if ($NativeHostLen -ge 512000) {
    throw "pdm-native-host.exe ($NativeHostLen bytes) exceeds 500 KiB budget!"
}

# 2. Build into an isolated staging directory
New-Item -ItemType Directory -Path $DistRoot -Force | Out-Null
$StageParent = Join-Path $env:TEMP ("pdm-pkg-" + [System.Guid]::NewGuid().ToString('N'))
$StageDir    = Join-Path $StageParent $BundleName
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

try {
    # 3. Copy executables, signed CRX3 & one-click Install-PDM.bat
    foreach ($entry in $RequiredExes.GetEnumerator()) {
        Copy-Item -LiteralPath $entry.Value -Destination (Join-Path $StageDir $entry.Key) -Force
    }
    if ($IncludeCrx) {
        Copy-Item -LiteralPath $CrxSrcPath -Destination (Join-Path $StageDir 'pdm-browser.crx') -Force
    }
    Copy-Item -LiteralPath (Join-Path $RepoRoot 'LICENSE') -Destination $StageDir
    Copy-Item -LiteralPath $InstallBatSrc -Destination (Join-Path $StageDir 'Install-PDM.bat') -Force

    # 4. Copy built Chromium MV3 browser extension (including _locales/zh_CN and _locales/en)
    $ExtTargetDir = Join-Path $StageDir 'browser-extension'
    Copy-Item -LiteralPath $ExtDistDir -Destination $ExtTargetDir -Recurse -Force
    if (Get-ChildItem -LiteralPath $ExtTargetDir -Recurse -File | Where-Object { $_.Extension -in '.pem', '.key', '.pfx', '.env' }) {
        throw 'Unexpected private files in extension bundle'
    }
    if ($InstallerOnly) {
        Build-Installer $StageDir
        return
    }

    # 5. Write Register-Browser-Extension.ps1 (manual fallback)
    $RegisterScript = @'
<#
.SYNOPSIS
    手动注册 哈DM (哈基米 Download Manager) 浏览器扩展原生消息宿主 (Chrome / Edge / Brave / Vivaldi / Opera / Chromium, HKCU)。
    说明：双击 Install-PDM.bat 或启动 pdm-ui.exe 时会自动注册，无需手动运行本脚本。
.EXAMPLE
    .\Register-Browser-Extension.ps1
#>
param(
    [string[]]$ExtensionId = @('ggajagfongigbcheckdcldgcbbffgenc'),
    [string]$HostExe = (Join-Path $PSScriptRoot 'pdm-native-host.exe')
)

$ErrorActionPreference = 'Stop'
$HostName = 'com.pdm.native_host'

if (-not (Test-Path -LiteralPath $HostExe -PathType Leaf)) {
    throw "未找到 pdm-native-host.exe: $HostExe"
}
$ResolvedHostExe = (Resolve-Path -LiteralPath $HostExe).Path

$Origins = [System.Collections.Generic.List[string]]::new()
foreach ($id in $ExtensionId) {
    $clean = $id.Trim().ToLowerInvariant()
    if ($clean -notmatch '^[a-p]{32}$') {
        throw "扩展 ID 格式无效: '$id'（必须为 32 位小写字母 a-p）"
    }
    $origin = "chrome-extension://$clean/"
    if (-not $Origins.Contains($origin)) {
        $Origins.Add($origin)
    }
}

$ManifestObj = [ordered]@{
    name            = $HostName
    description     = '哈DM (哈基米 Download Manager) Native Messaging Host'
    path            = $ResolvedHostExe
    type            = 'stdio'
    allowed_origins = @($Origins)
}
$ManifestJson = $ManifestObj | ConvertTo-Json -Depth 4
$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)

$LocalManifestPath = Join-Path (Split-Path -Parent $ResolvedHostExe) "$HostName.json"
[System.IO.File]::WriteAllText($LocalManifestPath, $ManifestJson, $Utf8NoBom)

$AppDataManifestDir = Join-Path $env:LOCALAPPDATA 'PDM\NativeMessaging'
New-Item -ItemType Directory -Path $AppDataManifestDir -Force | Out-Null
$AppDataManifestPath = Join-Path $AppDataManifestDir "$HostName.json"
[System.IO.File]::WriteAllText($AppDataManifestPath, $ManifestJson, $Utf8NoBom)

$RegKeys = @(
    "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\$HostName",
    "HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Vivaldi\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Opera Software\Opera Stable\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Chromium\NativeMessagingHosts\$HostName"
)
foreach ($k in $RegKeys) {
    New-Item -Path $k -Force | Out-Null
    Set-ItemProperty -Path $k -Name '(default)' -Value $AppDataManifestPath
}

Write-Host ""
Write-Host "[完成] 已成功注册 哈DM Native Messaging Host！" -ForegroundColor Green
Write-Host "  清单文件: $AppDataManifestPath"
Write-Host "  允许扩展: $($Origins -join ', ')"
'@
    [System.IO.File]::WriteAllText(
        (Join-Path $StageDir 'Register-Browser-Extension.ps1'),
        $RegisterScript,
        [System.Text.UTF8Encoding]::new($true)
    )

    # 6. Write Unregister-Browser-Extension.ps1
    $UnregisterScript = @'
<#
.SYNOPSIS
    卸载 哈DM (哈基米 Download Manager) 浏览器扩展原生消息宿主与自定义协议注册项 (HKCU)。
#>
$ErrorActionPreference = 'Stop'
$HostName = 'com.pdm.native_host'
$FixedExtId = 'ggajagfongigbcheckdcldgcbbffgenc'

$RegKeys = @(
    "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\$HostName",
    "HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Vivaldi\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Opera Software\Opera Stable\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Chromium\NativeMessagingHosts\$HostName",
    "HKCU:\Software\Google\Chrome\Extensions\$FixedExtId",
    "HKCU:\Software\Microsoft\Edge\Extensions\$FixedExtId",
    "HKCU:\Software\BraveSoftware\Brave-Browser\Extensions\$FixedExtId",
    "HKCU:\Software\Vivaldi\Extensions\$FixedExtId",
    "HKCU:\Software\Chromium\Extensions\$FixedExtId",
    "HKCU:\Software\Classes\pdm"
)
foreach ($k in $RegKeys) {
    if (Test-Path $k) {
        Remove-Item -Path $k -Recurse -Force
        Write-Host "已移除注册表项: $k"
    }
}

$ManifestPaths = @(
    (Join-Path $PSScriptRoot "$HostName.json"),
    (Join-Path $env:LOCALAPPDATA "PDM\NativeMessaging\$HostName.json")
)
foreach ($p in $ManifestPaths) {
    if (Test-Path -LiteralPath $p) {
        Remove-Item -LiteralPath $p -Force
        Write-Host "已删除清单文件: $p"
    }
}

Write-Host "[完成] 已清理 哈DM 浏览器原生通信与扩展注册信息。" -ForegroundColor Green
'@
    [System.IO.File]::WriteAllText(
        (Join-Path $StageDir 'Unregister-Browser-Extension.ps1'),
        $UnregisterScript,
        [System.Text.UTF8Encoding]::new($true)
    )

    # 7. Write accurate Chinese README-使用说明.txt (single-quoted literal here-string so backticks stay intact)
    $ReadmeTemplate = @'
============================================================
哈DM — 哈基米 Download Manager v__VERSION__ (Windows x64 便携版)
============================================================

一、快速开始（推荐双击 Install-PDM.bat）
------------------------------------------------------------
1. 双击本目录下的 Install-PDM.bat（或直接启动 pdm-ui.exe）：
   - 自动完成 Chrome / Edge / Brave / Vivaldi / Opera / Chromium 原生通信注册（HKCU，无需管理员权限）与 pdm:// 协议注册；
   - 自动创建开始菜单快捷方式并启动 哈DM 主界面（默认简体中文，可在设置中随时切换 English）；
   - 在 哈DM「新建下载」直接粘贴 YouTube / B 站（含分 P、番剧、b23.tv）/ 常规直链 / HLS / DASH / Magnet 磁力链接，即可自动获取封面、标题与全画质选项并高速多线程下载合并。
   - 如本机缺少解析或音视频合并组件，可在 哈DM「设置 -> 媒体引擎」中一键自动下载安装（yt-dlp / Deno / FFmpeg），无需任何命令行操作。

二、浏览器扩展连接（在网页视频右上角一键下载）
------------------------------------------------------------
受 Windows 版 Chrome/Edge 安全策略限制，非商店分发的本地扩展需在浏览器内一次性加载授权：
1. 打开 chrome://extensions 或 edge://extensions，开启右上角「开发者模式」；
2. 点击「加载已解压的扩展程序」，选择本目录下的 browser-extension 文件夹；
   （固定扩展 ID：__EXT_ID__，已内置固定公钥与完整中文界面，加载后自动握手绿灯连接！）
3. 打开任意 YouTube / B 站或常规视频网页，播放器右上角立即出现磨砂玻璃悬浮条「↓ 下载 1080P ▾」：
   - 点击左侧：按偏好画质一键后台开下，网页右下角显示实时速度与进度卡片（不抢焦点）；
   - 点击右侧箭头：展开画质、帧率、HDR、音轨、仅下载音频选择菜单。
4. 常用快捷键：
   - Alt + 左键点击：临时绕过 哈DM 使用浏览器原生下载；
   - Shift + Alt + 左键点击：强制将任意链接交给 哈DM 下载；
   - Alt + Shift + D：呼出当前视频的下载画质菜单；
   - Alt + Shift + P：快速暂停/恢复当前网站的下载接管；
   - Alt + Shift + M：打开 哈DM 扩展弹窗。

三、完全退出与卸载
------------------------------------------------------------
- 默认关闭窗口后 WebView2 进程完全释放（0 B UI 内存），轻量后台 pdm-daemon.exe 驻留系统托盘继续下载；
- 完全退出：右键系统托盘 哈DM 图标 ->「退出 哈DM」，或在设置取消「关闭窗口时最小化到托盘」；
- 移除浏览器注册项：运行 .\Unregister-Browser-Extension.ps1；
- 数据与缓存目录：%LOCALAPPDATA%\PDM\

四、目录文件清单
------------------------------------------------------------
- Install-PDM.bat                   一键初始化注册并启动 哈DM
- pdm-ui.exe                        桌面主界面（Tauri v2 + Windows 11 Mica 原生外观）
- pdm-daemon.exe                    超轻量常驻守护进程、统一媒体调度与中文系统托盘
- pdm-transfer.exe                  按需多线程 / HTTP3 / 双引擎媒体解析 / BitTorrent 下载引擎
- pdm-cli.exe                       命令行客户端
- pdm-native-host.exe               极简同步浏览器原生通信宿主（< 500 KiB）
- pdm-browser.crx                   官方签名构建可选附件（ID: __EXT_ID__）
- browser-extension\                解压版 Chromium MV3 扩展目录（含 zh_CN / en 语言包）
- CHECKSUMS.txt                     所有可执行文件与 CRX3 的 SHA-256 校验值
'@
    $ReadmeText = $ReadmeTemplate.Replace('__VERSION__', $Version).Replace('__EXT_ID__', $FixedExtId)
    [System.IO.File]::WriteAllText(
        (Join-Path $StageDir 'README-使用说明.txt'),
        $ReadmeText,
        [System.Text.UTF8Encoding]::new($true)
    )

    # 8. Generate CHECKSUMS.txt (SHA-256 of all .exe files + pdm-browser.crx + Install-PDM.bat)
    $ChecksumLines = @()
    $FilesToHash = @($RequiredExes.Keys) + @('Install-PDM.bat', 'LICENSE')
    if ($IncludeCrx) { $FilesToHash += 'pdm-browser.crx' }
    foreach ($fileName in $FilesToHash) {
        $filePath = Join-Path $StageDir $fileName
        $hash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
        $ChecksumLines += "$hash  $fileName"
    }
    [System.IO.File]::WriteAllText(
        (Join-Path $StageDir 'CHECKSUMS.txt'),
        ($ChecksumLines -join "`r`n") + "`r`n",
        [System.Text.UTF8Encoding]::new($false)
    )

    # 9. Create portable ZIP archive directly from isolated staging directory
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal -Force
    $ZipHash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$ZipPath.sha256" -Value "$ZipHash  $BundleName.zip" -Encoding ascii

    # 9b. Deploy staged bundle into $BundleDir (NEVER force-stop running instances unless -ForceStop is passed)
    if ($ForceStop) {
        $ExistingCli = Join-Path $BundleDir 'pdm-cli.exe'
        if (Test-Path -LiteralPath $ExistingCli -PathType Leaf) {
            try { & $ExistingCli shutdown 2>$null | Out-Null } catch {}
            Start-Sleep -Milliseconds 300
        }
        Get-Process -ErrorAction SilentlyContinue | Where-Object {
            $_.Path -and $_.Path.StartsWith($BundleDir, [System.StringComparison]::OrdinalIgnoreCase)
        } | ForEach-Object {
            Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
        }
        Start-Sleep -Milliseconds 200
    } else {
        $RunningInBundle = @(Get-Process -ErrorAction SilentlyContinue | Where-Object {
            $_.Path -and $_.Path.StartsWith($BundleDir, [System.StringComparison]::OrdinalIgnoreCase)
        })
        if ($RunningInBundle.Count -gt 0) {
            Write-Warning "Active PDM process detected in $BundleDir ($($RunningInBundle.ProcessName -join ', ')); ZIP archive is up-to-date. Leaving live directory untouched to avoid mixed binary versions — re-run with -ForceStop to shut down cleanly and replace."
            $zipItem = Get-Item -LiteralPath $ZipPath
            Write-Host "ZIP: $($zipItem.FullName) ($($zipItem.Length) bytes)"
            return
        }
    }

    $cleanReplaceOk = $false
    if (Test-Path -LiteralPath $BundleDir) {
        try {
            Remove-Item -LiteralPath $BundleDir -Recurse -Force -ErrorAction Stop
            $cleanReplaceOk = $true
        } catch {
            $cleanReplaceOk = $false
        }
    } else {
        $cleanReplaceOk = $true
    }

    if ($cleanReplaceOk) {
        Copy-Item -LiteralPath $StageDir -Destination $BundleDir -Recurse -Force
    } else {
        $LiveExtDir = Join-Path $BundleDir 'browser-extension'
        if (Test-Path -LiteralPath $LiveExtDir) {
            Remove-Item -LiteralPath $LiveExtDir -Recurse -Force
        }
        Copy-Item -LiteralPath (Join-Path $StageDir 'browser-extension') -Destination $LiveExtDir -Recurse -Force

        Get-ChildItem -LiteralPath $StageDir -File | ForEach-Object {
            $srcFile = $_
            $destFile = Join-Path $BundleDir $srcFile.Name
            try {
                Copy-Item -LiteralPath $srcFile.FullName -Destination $destFile -Force -ErrorAction Stop
            } catch {
                $srcHash  = (Get-FileHash -LiteralPath $srcFile.FullName -Algorithm SHA256).Hash
                $destHash = if (Test-Path -LiteralPath $destFile) { (Get-FileHash -LiteralPath $destFile -Algorithm SHA256).Hash } else { '' }
                if ($srcHash -eq $destHash) {
                    Write-Host "Skipped locked byte-identical file: $($srcFile.Name)" -ForegroundColor Yellow
                } elseif ($ForceStop) {
                    Get-Process -ErrorAction SilentlyContinue | Where-Object {
                        $_.Path -and $_.Path.Equals($destFile, [System.StringComparison]::OrdinalIgnoreCase)
                    } | Stop-Process -Force -ErrorAction SilentlyContinue
                    Start-Sleep -Milliseconds 150
                    Copy-Item -LiteralPath $srcFile.FullName -Destination $destFile -Force -ErrorAction Stop
                } else {
                    Write-Warning "File is locked by a running PDM process ($($srcFile.Name)); ZIP archive is up-to-date. Re-run with -ForceStop to overwrite live directory."
                }
            }
        }
    }

    # 10. Optional immediate browser registration (preserves existing startup setting!)
    if ($DeployAndRegister) {
        $DeployedDaemon = Join-Path $BundleDir 'pdm-daemon.exe'
        Write-Host ""
        Write-Host "Running one-click browser auto-registration via: $DeployedDaemon --register-browsers" -ForegroundColor Cyan
        & $DeployedDaemon --register-browsers
        if ($LASTEXITCODE -ne 0) {
            throw "pdm-daemon.exe --register-browsers failed with exit code $LASTEXITCODE"
        }
    }

    # 11. Use the same compiler and prerequisites as the standalone installer build.
    if (Test-Path -LiteralPath (Join-Path $RepoRoot 'target\inno643\tools\ISCC.exe')) {
        Build-Installer $StageDir
    } else {
        Write-Host 'Run scripts\build-installer.ps1 to prepare the installer toolchain.'
    }

    # 12. Print summary
    Write-Host ""
    Write-Host "=== Packaged $BundleName ===" -ForegroundColor Green
    Get-ChildItem -LiteralPath $BundleDir | Select-Object Name, Length | Format-Table -AutoSize
    $zipItem = Get-Item -LiteralPath $ZipPath
    Write-Host "ZIP: $($zipItem.FullName) ($($zipItem.Length) bytes)"
    Write-Host ""
    Write-Host "SHA-256 CHECKSUMS:"
    $ChecksumLines | ForEach-Object { Write-Host "  $_" }
} finally {
    if (Test-Path -LiteralPath $StageParent) {
        Remove-Item -LiteralPath $StageParent -Recurse -Force -ErrorAction SilentlyContinue
    }
}
