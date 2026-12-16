[HaDM](../README.en.md)　/　**Developer guide**　·　[简体中文](development.zh-CN.md)　·　[User guide](guide.en.md)

# Build and maintain HaDM

## Build the installer

Use Windows x64 with the Visual Studio Build Tools **Desktop development with C++** workload, Windows SDK, Rust stable for MSVC (1.96 or later), Node.js 24, pnpm 10 and PowerShell 7.3 or later. The desktop needs WebView2. The build script uses Windows `curl.exe` and downloads dependencies.

```powershell
git clone https://github.com/l3onhardt/HaDM.git
cd HaDM
pwsh -File scripts/build-installer.ps1
```

The script checks SHA-256 hashes for the Inno Setup package and Simplified Chinese translation, verifies the Microsoft signature on the WebView2 bootstrapper and caches tools under `target/`. The UI and extension use separate pnpm lockfiles. The Rust workspace and Tauri application each have their own Cargo lockfile.

Look for `HaDM-1.0.0-Setup-x64.exe` and its `.exe.sha256` in `dist/`. Pass `-PrepareToolsOnly` to provision just the packaging tools. Packaging stages files separately and leaves installation to you.

## Run and debug

```powershell
pnpm --dir apps/pdm-ui install --frozen-lockfile
pnpm --dir extensions/pdm-browser install --frozen-lockfile
pnpm --dir extensions/pdm-browser build
pnpm --dir apps/pdm-ui dev
```

Visit the [local preview](http://127.0.0.1:1420/?mock=1). The `mock=1` flag loads sample tasks. Append `&theme=dark&inspect=1` to inspect the dark theme and task drawer. Real transfers and Windows integration require the desktop application. Run `pdm-ui.exe --mock --view setup` to preview onboarding.

Load `extensions/pdm-browser/dist` from `chrome://extensions/` or `edge://extensions/`. Rebuild and reload the extension after changing its scripts. If you already have a release installed, check the folder loaded by your browser profile.

### Extension signing

A source checkout builds a loadable MV3 directory. The public key in `public/manifest.json` determines the extension ID. Official builds also supply a local signing file at `extensions/pdm-browser/keys/pdm-ext-dev.pem`. The packer checks the public key and signature before writing CRX3. Keep the private key with the publisher. Tests generate an ephemeral RSA key.

Forks publishing under their own identity should update the manifest public key, native host origins, registration scripts and fixed-ID tests together. Windows Authenticode signing is a separate process.

## Processes and code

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

| Entry points | Responsibilities |
| --- | --- |
| [Desktop](../apps/pdm-ui/src) · [Tauri](../apps/pdm-ui/src-tauri/src) | React UI, state, localization, native windows and IPC adapter |
| [Extension](../extensions/pdm-browser/src) · [Host](../crates/pdm-native-host/src) | Player menus, request observation, download capture and native messages |
| [Daemon](../crates/pdm-daemon/src) · [IPC](../crates/pdm-ipc/src) | Queue, tray, events, named pipes and discovery |
| [Transfer](../crates/pdm-transfer/src) · [Network](../crates/pdm-net/src) | Workers, segments, HTTP/1.1, HTTP/2 and opportunistic HTTP/3 |
| [Resolver](../crates/pdm-resolver/src) · [Media](../crates/pdm-media/src) | Site routing, tool detection, HLS, DASH and muxing |
| [Torrents](../crates/pdm-torrent/src) · [Storage](../crates/pdm-storage/src) | Metadata, peers, pieces, checkpoints and SQLite persistence |

Internal executable names use the `pdm-` prefix. The default runtime directory is `%LOCALAPPDATA%\PDM`. Keep `runtime.json` out of reports because it contains connection details and a bearer token. Desktop traffic uses local Windows named pipes.

## CLI

Start HaDM and open PowerShell in the installation directory. Substitute a URL for a file you can download. The `--paused` flag creates a paused task.

```powershell
.\pdm-cli.exe --json health
.\pdm-cli.exe browser status
.\pdm-cli.exe list --limit 10
.\pdm-cli.exe add 'https://example.org/file.zip' --paused
```

See `pdm-cli.exe --help` for all commands. Use the latest task ID and revision for mutations. `browser status` inspects integration, while `browser repair` registers the browser host again for the current user.

## Tests and contributions

Run these checks from the repository root. The native Tauri tests start an isolated daemon when `target/release/pdm-daemon.exe` is available.

```powershell
cargo test --locked --workspace --tests
cargo test --locked --manifest-path apps/pdm-ui/src-tauri/Cargo.toml --lib
pnpm --dir apps/pdm-ui test
pnpm --dir extensions/pdm-browser typecheck
pnpm --dir extensions/pdm-browser test
```

In a pull request, describe the problem, reproduction steps and test results. Keep Chinese and English strings in sync. When editing IPC, check the Rust, desktop and extension contracts together. Use sample data for screenshots. Keep personal data, keys and build artifacts out of commits.

## Release checklist

1. Align workspace, Tauri, frontend, extension manifest and installer versions. Update release links in both READMEs.
2. Run the build script. Check install, browser handshake, upgrade and uninstall on clean Windows. Use `/VERYSILENT /NORESTART` for silent setup. Users enable the extension inside the browser.
3. Tag the release commit and attach the Windows installer and its SHA-256 file. If applying Authenticode, compute the checksum after signing.

<a id="inbox"></a>
## Self-hosted feedback inbox

The public release exports local reports. The optional Python 3 receiver uses SQLite. The following commands import a report, list reports and start the receiver respectively. Use `--db` to choose a private storage path.

```powershell
python scripts/feedback-inbox.py --import-files ./report.json
python scripts/feedback-inbox.py --list
python scripts/feedback-inbox.py --port 8787
```

Proxy HTTPS `OPTIONS` and `POST` requests for `/v1/feedback` to `127.0.0.1:8787`. Preserve the Origin header, rate-limit requests and cap the request body at 16 KiB. The receiver returns the submitted ID after storage. Identical retries share one record. A changed payload with the same ID is rejected. The CLI provides local access to reports.

To enable sending in a custom build, replace the example domain and run `pwsh -File scripts/build-installer.ps1 -FeedbackUrl https://feedback.example.org/v1/feedback`. Review proxy logging and data retention for your deployment.

The early [architecture](architecture.md), [protocol](protocol-and-ipc.md), [desktop](design-system.md) and [extension](media-extension-ux.md) documents describe design targets. Check implementation and tests for shipped behavior. HaDM uses the [MIT License](../LICENSE).
