@echo off
setlocal EnableExtensions
chcp 65001 >nul 2>&1

set "PDM_DIR=%~dp0"
if "%PDM_DIR:~-1%"=="\" set "PDM_DIR=%PDM_DIR:~0,-1%"

echo ============================================================
echo   哈DM — 哈基米 Download Manager v1.0.0 一键初始化与浏览器配置
echo ============================================================
echo.

if not exist "%PDM_DIR%\pdm-daemon.exe" (
    echo [错误] 未找到 pdm-daemon.exe，请在完整的 哈DM 发布目录中运行本脚本。
    pause
    exit /b 1
)
if not exist "%PDM_DIR%\pdm-ui.exe" (
    echo [错误] 未找到 pdm-ui.exe，请在完整的 哈DM 发布目录中运行本脚本。
    pause
    exit /b 1
)

echo [1/3] 正在注册浏览器原生通信组件 (HKCU，无需管理员权限)...
"%PDM_DIR%\pdm-daemon.exe" --register-browsers >nul
if errorlevel 1 (
    echo [警告] 自动注册返回异常，您稍后可在 哈DM「设置 - 浏览器集成」中点击一键修复。
) else (
    echo       原生通信宿主与 pdm:// 协议注册成功。
)

echo [2/3] 正在创建开始菜单快捷方式...
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$s = New-Object -ComObject WScript.Shell; $p = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\哈DM.lnk'; $sc = $s.CreateShortcut($p); $sc.TargetPath = Join-Path $env:PDM_DIR 'pdm-ui.exe'; $sc.WorkingDirectory = $env:PDM_DIR; $sc.Description = '哈DM — 哈基米 Download Manager'; $sc.Save()" >nul 2>&1

echo [3/3] 正在启动 哈DM 桌面端...
start "" "%PDM_DIR%\pdm-ui.exe"

echo.
echo [完成] 哈DM（哈基米 Download Manager）已启动！
echo   - 粘贴任意 YouTube / B 站 / 直链 / 磁力链接即可立即解析下载。
echo   - 如需在 Chrome / Edge 网页播放器右上角显示悬浮下载条：
echo     打开 chrome://extensions 或 edge://extensions -> 开启开发者模式 -> 加载已解压的扩展程序，
echo     选择目录: %PDM_DIR%\browser-extension
echo.
timeout /t 4 >nul
endlocal
