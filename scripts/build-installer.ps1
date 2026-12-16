#requires -Version 7.3
# pwsh -File scripts/build-installer.ps1 [-FeedbackUrl https://your-host/v1/feedback]
param([uri]$FeedbackUrl, [switch]$PrepareToolsOnly)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$Root = Split-Path -Parent $PSScriptRoot
$Cache = Join-Path $Root 'target'
New-Item -ItemType Directory -Path $Cache -Force | Out-Null

function Get-VerifiedFile($Name, $Url, $Hash) {
    $Path = Join-Path $Cache $Name
    if (!(Test-Path -LiteralPath $Path -PathType Leaf)) {
        curl.exe --fail --silent --show-error --location --retry 2 --remove-on-error --proto '=https' -o $Path $Url
    }
    if ($Hash -and (Get-FileHash -LiteralPath $Path).Hash -ne $Hash) { throw "Checksum mismatch: $Name" }
    return $Path
}

$Archive = Get-VerifiedFile 'inno643.zip' 'https://api.nuget.org/v3-flatcontainer/tools.innosetup/6.4.3/tools.innosetup.6.4.3.nupkg' '9D67A2B1155CA5BC825475CEB907AA357C5FEB42E474CFD5347EDDEEF5AD92A5'
Expand-Archive -LiteralPath $Archive -DestinationPath (Join-Path $Cache 'inno643') -Force
$null = Get-VerifiedFile 'zh.isl' 'https://raw.githubusercontent.com/jrsoftware/issrc/is-6_4_3/Files/Languages/Unofficial/ChineseSimplified.isl' 'DCECA9FEA16EA057A64012AC8744A1ECA7DC6CE3187D0C8991ACCBB539F2D4A0'
$Bootstrap = Get-VerifiedFile 'MicrosoftEdgeWebview2Setup.exe' 'https://go.microsoft.com/fwlink/p/?LinkId=2124703'
$Signature = Get-AuthenticodeSignature -LiteralPath $Bootstrap
if ($Signature.Status -ne 'Valid' -or $Signature.SignerCertificate.Subject -notlike 'CN=Microsoft Corporation,*') {
    throw 'WebView2 bootstrapper signature invalid'
}

Add-Type -AssemblyName System.Drawing
$Logo = [Drawing.Image]::FromFile((Join-Path $Root 'docs\assets\hadm-icon-512.png'))
function New-WizardImage($Name, $Width, $Height, $Size, $Top) {
    $Canvas = [Drawing.Bitmap]::new($Width, $Height, [Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $Graphics = [Drawing.Graphics]::FromImage($Canvas)
    $Brush = [Drawing.Drawing2D.LinearGradientBrush]::new([Drawing.Rectangle]::new(0,0,$Width,$Height), [Drawing.Color]::FromArgb(255,226,195), [Drawing.Color]::FromArgb(249,111,52), 65.0)
    try {
        $Graphics.Clear([Drawing.Color]::White)
        if ($Width -ne $Height) { $Graphics.FillRectangle($Brush,0,0,$Width,$Height) }
        $Graphics.InterpolationMode = 'HighQualityBicubic'
        $Graphics.DrawImage($Logo, [int](($Width-$Size)/2), $Top, $Size, $Size)
        $Canvas.Save((Join-Path $Cache $Name), [Drawing.Imaging.ImageFormat]::Bmp)
    } finally { $Graphics.Dispose(); $Canvas.Dispose(); $Brush.Dispose() }
}
try {
    New-WizardImage 'HaDM-small.bmp' 110 110 100 5
    New-WizardImage 'HaDM-side.bmp' 328 628 236 152
} finally { $Logo.Dispose() }
if ($PrepareToolsOnly) { return }

$PreviousConfig = $env:TAURI_CONFIG
$PreviousUrl = $env:VITE_HADM_FEEDBACK_URL
Push-Location $Root
try {
    $Config = Get-Content -Raw apps/pdm-ui/src-tauri/tauri.conf.json | ConvertFrom-Json
    $env:TAURI_CONFIG = $null
    $env:VITE_HADM_FEEDBACK_URL = $null
    if ($FeedbackUrl) {
        if (!$FeedbackUrl.IsAbsoluteUri -or $FeedbackUrl.Scheme -ne 'https' -or $FeedbackUrl.UserInfo -or $FeedbackUrl.Query -or $FeedbackUrl.Fragment) {
            throw 'Provide an HTTPS feedback endpoint without credentials, query string or fragment'
        }
        $env:VITE_HADM_FEEDBACK_URL = $FeedbackUrl.AbsoluteUri
        $Csp = $Config.app.security.csp + ' ' + $FeedbackUrl.GetLeftPart([UriPartial]::Authority)
        $env:TAURI_CONFIG = @{app=@{security=@{csp=$Csp}}} | ConvertTo-Json -Depth 4 -Compress
    }
    foreach ($Project in @('extensions/pdm-browser', 'apps/pdm-ui')) {
        pnpm --dir $Project install --frozen-lockfile
        pnpm --dir $Project build
    }
    cargo build --locked --release -p pdm-daemon -p pdm-transfer -p pdm-cli
    cargo build --locked --profile compact -p pdm-native-host
    cargo build --locked --release --manifest-path apps/pdm-ui/src-tauri/Cargo.toml
    & (Join-Path $PSScriptRoot 'package-release.ps1') -Version $Config.version -InstallerOnly
} finally {
    Pop-Location
    $env:TAURI_CONFIG = $PreviousConfig
    $env:VITE_HADM_FEEDBACK_URL = $PreviousUrl
}
