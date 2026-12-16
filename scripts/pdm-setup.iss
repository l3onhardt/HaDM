; Build with pwsh -File scripts\build-installer.ps1
#define MyAppName "哈DM"
#define MyAppExeName "pdm-ui.exe"
#define MyDaemonExeName "pdm-daemon.exe"
#define WebViewSetup "MicrosoftEdgeWebview2Setup.exe"

[Setup]
AppId={{8E92D6F4-4B7A-47B3-9D1C-5E78C3F2A100}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=哈DM
VersionInfoDescription=哈DM — 哈基米 Download Manager
VersionInfoVersion={#MyAppVersion}
DisableProgramGroupPage=yes
DisableReadyPage=yes
MinVersion=10.0
ShowLanguageDialog=no
DefaultDirName={localappdata}\Programs\HaDM
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=HaDM-{#MyAppVersion}-Setup-x64
SetupIconFile=..\apps\pdm-ui\src-tauri\icons\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
WizardSmallImageFile=..\target\HaDM-small.bmp
WizardImageFile=..\target\HaDM-side.bmp
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "zhcn"; MessagesFile: "..\target\zh.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
zhcn.Desktop=创建桌面快捷方式
english.Desktop=Create a desktop shortcut
zhcn.StartApp=启动哈DM 并连接浏览器
english.StartApp=Launch HaDM and connect a browser
zhcn.Connect=连接浏览器
english.Connect=Connect browser
zhcn.Runtime=正在安装 Microsoft Edge WebView2 运行时…
english.Runtime=Installing Microsoft Edge WebView2 Runtime…
zhcn.RuntimeError=无法安装 WebView2。请检查网络，或安装 Microsoft Edge WebView2 运行时后重试。
english.RuntimeError=Check your connection or install Microsoft Edge WebView2 Runtime, then retry.

[Messages]
zhcn.FinishedHeadingLabel=哈DM 已安装
zhcn.FinishedLabel=浏览器扩展已随应用安装。首次使用时，在浏览器中加载并启用扩展，即可接管网页下载。%n%n遇到问题？打开侧栏的“问题反馈”，即可分享错误报告。
english.FinishedLabel=The browser extension is included. Load and enable it in your browser to capture downloads.%n%nUse Feedback in the sidebar to share an error report.

[Tasks]
Name: "desktopicon"; Description: "{cm:Desktop}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\target\{#WebViewSetup}"; Flags: dontcopy
Source: "{#SourceBundleDir}\pdm-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\pdm-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\pdm-transfer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\pdm-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\pdm-native-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceBundleDir}\pdm-browser.crx"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceBundleDir}\browser-extension\*"; DestDir: "{app}\browser-extension"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"
Name: "{group}\{cm:Connect}"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--view settings"; WorkingDir: "{app}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyDaemonExeName}"; Parameters: "--register-browsers"; WorkingDir: "{app}"; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Parameters: "--view setup"; Description: "{cm:StartApp}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Flags: nowait runasoriginaluser; Check: WizardSilent

[UninstallRun]
Filename: "{app}\pdm-cli.exe"; Parameters: "shutdown"; WorkingDir: "{app}"; Flags: runhidden waituntilterminated; RunOnceId: "ShutdownPdmDaemon"; Check: OwnsProtocol
Filename: "{app}\{#MyDaemonExeName}"; Parameters: "--unregister-browsers"; WorkingDir: "{app}"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterPdmBrowser"

[UninstallDelete]
Type: files; Name: "{app}\com.pdm.native_host.json"

[Code]
function OwnsProtocol: Boolean;
var Cmd: String;
begin
  Result := RegQueryStringValue(HKCU, 'Software\Classes\pdm\shell\open\command', '', Cmd) and
    (CompareText(Cmd, ExpandConstant('"{app}\{#MyDaemonExeName}" --handle-uri "%1"')) = 0);
end;

function HasRuntime(Root: Integer): Boolean;
var Version: String;
begin
  Result := RegQueryStringValue(Root, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) and
    (Version <> '') and (Version <> '0.0.0.0');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var ExitCode: Integer;
begin
  Result := '';
  if HasRuntime(HKLM32) or HasRuntime(HKCU) then exit;
  WizardForm.PreparingLabel.Caption := CustomMessage('Runtime');
  ExtractTemporaryFile('{#WebViewSetup}');
  if not Exec(ExpandConstant('{tmp}\{#WebViewSetup}'), '/silent /install', '', SW_HIDE, ewWaitUntilTerminated, ExitCode)
    or not (HasRuntime(HKLM32) or HasRuntime(HKCU)) then
    Result := CustomMessage('RuntimeError');
end;
