[哈DM](../README.md)　/　**开发手册**　·　[English](development.en.md)　·　[使用手册](guide.zh-CN.md)

# 构建与维护哈DM

## 第一次构建

目标平台为 Windows x64。安装 Visual Studio Build Tools 的“使用 C++ 的桌面开发”工作负载和 Windows SDK，安装 Rust stable（MSVC，1.96 或更高）、Node.js 24、pnpm 10、PowerShell 7.3 或更新版。运行桌面端需要 WebView2。构建脚本使用 Windows 的 `curl.exe` 并需要联网获取依赖。

```powershell
git clone https://github.com/l3onhardt/HaDM.git
cd HaDM
pwsh -File scripts/build-installer.ps1
```

脚本先检查 Inno Setup 编译器压缩包和简体中文语言文件的 SHA-256，再验证微软 WebView2 引导程序签名。下载的工具缓存在 `target/` 中。两个前端各自使用 pnpm 锁文件，Rust 工作区和 Tauri 工程各自使用 Cargo 锁文件。

完成后在 `dist/` 找到 `HaDM-1.0.0-Setup-x64.exe` 和 `.exe.sha256`。只需要准备打包工具时可加 `-PrepareToolsOnly`。构建脚本使用独立暂存目录，不会启动新安装程序。

## 运行与调试

```powershell
pnpm --dir apps/pdm-ui install --frozen-lockfile
pnpm --dir extensions/pdm-browser install --frozen-lockfile
pnpm --dir extensions/pdm-browser build
pnpm --dir apps/pdm-ui dev
```

在浏览器里打开 [本地示例界面](http://127.0.0.1:1420/?mock=1)。`mock=1` 使用内置任务，可配合 `&theme=dark&inspect=1` 检查深色主题和详情抽屉。真实下载和 Windows 原生窗口功能需要桌面程序。可用 `pdm-ui.exe --mock --view setup` 预览首次启动页。

通过 `chrome://extensions/` 或 `edge://extensions/` 加载 `extensions/pdm-browser/dist`。修改脚本后重新构建并在浏览器中重新加载扩展。安装过发布版时请先确认当前配置文件加载的扩展目录。

### 扩展签名

源码构建默认生成可加载的 MV3 目录。`public/manifest.json` 中的公钥决定扩展 ID。官方发行环境额外提供本地签名文件 `extensions/pdm-browser/keys/pdm-ext-dev.pem`，打包程序核对公钥与签名后生成 CRX3。公钥可随源码分发，私钥仅由发行者保管。测试会生成临时 RSA 密钥。

独立发行的分支若使用自己的身份，需要同步更新扩展公钥、原生宿主允许的来源、注册脚本和固定 ID 测试。Windows EXE 的 Authenticode 签名是另一套流程。

## 进程与代码

```mermaid
flowchart LR
  Browser[Chromium MV3] -->|Native Messaging| Host[pdm-native-host]
  Host -->|Named pipe| D[pdm-daemon]
  UI[React + Tauri] -->|Named pipe| D
  CLI[pdm-cli] --> D
  D <-->|Tasks| DB[(SQLite)]
  D --> R[pdm-resolver]
  D --> T[pdm-transfer]
  T --> H[HTTP / HLS / DASH]
  T --> B[BitTorrent]
```

| 入口 | 负责内容 |
| --- | --- |
| [桌面](../apps/pdm-ui/src) · [Tauri](../apps/pdm-ui/src-tauri/src) | React 组件、状态、国际化、原生窗口和 IPC 适配 |
| [扩展](../extensions/pdm-browser/src) · [宿主](../crates/pdm-native-host/src) | 页面媒体菜单、请求观察、下载接管、原生消息转发 |
| [后台](../crates/pdm-daemon/src) · [协议](../crates/pdm-ipc/src) | 队列、托盘、事件、命名管道和运行时发现 |
| [传输](../crates/pdm-transfer/src) · [网络](../crates/pdm-net/src) | 工作进程、分段、HTTP/1.1 与 HTTP/2、按服务端能力尝试 HTTP/3 |
| [解析](../crates/pdm-resolver/src) · [媒体](../crates/pdm-media/src) | 站点路由、工具检测、HLS / DASH、音视频合并 |
| [种子](../crates/pdm-torrent/src) · [存储](../crates/pdm-storage/src) | 元数据、节点、分片、断点和 SQLite 持久化 |

内部程序沿用 `pdm-` 前缀。默认运行目录为 `%LOCALAPPDATA%\PDM`。`runtime.json` 含进程连接信息和认证令牌，错误报告应排除该文件。桌面与后台通过本机命名管道通信。

## 命令行

先启动桌面应用，在安装目录打开 PowerShell。把示例地址换成你有权下载的文件。`--paused` 仅创建暂停任务。

```powershell
.\pdm-cli.exe --json health
.\pdm-cli.exe browser status
.\pdm-cli.exe list --limit 10
.\pdm-cli.exe add 'https://example.org/file.zip' --paused
```

通过 `pdm-cli.exe --help` 查看完整命令。变更任务时使用最新的 ID 和修订号。`browser status` 用于检查连接，`browser repair` 会重新注册当前用户的浏览器集成。

## 验证与贡献

在根目录执行以下检查。Tauri 原生测试在找到 `target/release/pdm-daemon.exe` 时还会启动隔离的后台实例。

```powershell
cargo test --locked --workspace --tests
cargo test --locked --manifest-path apps/pdm-ui/src-tauri/Cargo.toml --lib
pnpm --dir apps/pdm-ui test
pnpm --dir extensions/pdm-browser typecheck
pnpm --dir extensions/pdm-browser test
```

提交 PR 时说明用户遇到的问题、复现步骤和实际验证结果。调整界面时同步更新中英文文案。修改 IPC 时核对 Rust、桌面和浏览器端的请求及响应。截图请使用示例任务，提交前排除个人数据、密钥和构建产物。

## 发布与反馈

1. 同步工作区、Tauri、前端包、扩展清单及安装脚本的版本号，更新 README 的发行链接。
2. 运行构建脚本，在干净 Windows 环境检查安装、扩展握手、覆盖安装及卸载。静默安装可使用 `/VERYSILENT /NORESTART`，浏览器内启用扩展由用户完成。
3. 使用对应版本的 Git 标签创建 Release，附安装程序和匹配的 SHA-256 文件。若对 EXE 签名，签名后再计算摘要。
4. 默认发行版只生成本地反馈文件。自托管接收端和 HTTPS 构建参数见 [反馈收件箱](../scripts/feedback-inbox.md)。

早期[架构](architecture.md)、[协议](protocol-and-ipc.md)、[桌面设计](design-system.md)和[扩展设计](media-extension-ux.md)记录了设计目标。实际行为以当前代码与测试为准。项目采用 [MIT 许可证](../LICENSE)。
