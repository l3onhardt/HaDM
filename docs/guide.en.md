[HaDM](../README.en.md)　/　**User guide**　·　[简体中文](guide.zh-CN.md)　·　[Developer guide](development.en.md)

# From a link to a finished download

[Install](#install) · [Browser](#browser) · [Media](#media) · [Tasks](#tasks) · [Shortcuts](#keys) · [Troubleshooting](#help) · [Privacy and feedback](#feedback) · [Uninstall](#remove)

<a id="install"></a>
## Install and verify

Download `HaDM-1.2.0-Setup-x64.exe` and the matching `.sha256` file from [v1.2.0](https://github.com/l3onhardt/HaDM/releases/tag/v1.2.0). GitHub’s Source code archives are for developers. Windows may display an unknown publisher prompt because this installer is unsigned.

Open PowerShell in the folder containing both files. A result of `True` means the file matches the published digest. If you get `False`, download both files again and check that their versions match.

```powershell
$file = 'HaDM-1.2.0-Setup-x64.exe'
$expected = ((Get-Content -LiteralPath "$file.sha256" -Raw).Trim() -split '\s+')[0]
(Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -eq $expected
```

Run setup, choose an installation folder and decide whether you want a desktop shortcut. Setup defaults to `%LOCALAPPDATA%\Programs\HaDM` and registers the `pdm://` protocol and browser host for the current user. Microsoft’s bootstrapper needs internet access if the WebView2 Runtime is missing.

Switch the desktop language under **设置 → 外观与语言 → 界面语言 → English**. Direct downloads work independently of browser integration. Press **Ctrl + N**, paste a URL, check the name and folder, and start the download. You can also press **Ctrl + V** in the main window.

<a id="browser"></a>
## Connect Chrome or Edge

![Browser integration with a separate connection indicator for each browser](assets/connect-en.png)

1. Choose **Browser integration** in the sidebar. Choose a browser, then select **Open & copy path**. Expand **Other browsers** if necessary.
2. If the page does not open, enter `chrome://extensions/` or `edge://extensions/` in the address bar.
3. Enable **Developer mode**, choose **Load unpacked** and paste the copied path. Select the `browser-extension` folder containing `manifest.json`.
4. Return to HaDM and click **Recheck**. **Connected** confirms a live handshake with the service. Refresh any tabs that were open before installation.

Enable the extension in each browser profile you use. Keep the extension folder in place. If you previously loaded a portable copy, check the folder in the extension details. Load the new folder after moving HaDM.

**An older extension is disabled with an unknown source or Chrome Web Store warning.** Verify that the disabled entry has ID `ggajagfongigbcheckdcldgcbbffgenc`. Removing it may clear extension preferences. Remove that entry and follow the steps above to load the `browser-extension` folder from a trusted installation. Avoid dragging in an old `.crx` file. If your organization blocks local extensions, paste links directly into HaDM.

**Per-site controls**　Hold Alt while clicking a link to use your browser, or Shift + Alt to request capture by HaDM. The extension popup lets you pause capture or hide the player button on the current site. To filter multiple links on a page, open the batch action in the browser context menu.

<a id="media"></a>
## Video, audio and quality

Paste a video page URL, HLS playlist or DASH manifest. You can also start playback and open the download menu over the player. HaDM tries its Bilibili parser first and can fall back to yt-dlp. Quality, frame rate, HDR, audio tracks and container choices depend on the source and your access to it.

| Goal | Where to look |
| --- | --- |
| Keep a preferred quality | **Settings → Video and audio** for resolution, frame rate and HDR preferences |
| Save sound only | Open the player menu and choose **Audio only** when available |
| Resolve pages or merge media | **Install missing tools** on first launch, or **Settings → Media tools** for individual updates |
| Use local executables | Choose an EXE for each tool in **Settings → Network and advanced** |

**yt-dlp** resolves web pages. **Deno** or a compatible **Node.js** supplies the JavaScript runtime. **FFmpeg and FFprobe** handle merging and inspection. Optional installation downloads third-party tools over the internet. DRM-protected content and ongoing live streams may be unavailable.

<a id="tasks"></a>
## Manage tasks and bandwidth

- **Batch downloads**　Paste multiple links or a message into the search box and choose the links you want. Select **Stop after this item** to pause submission. After partial success, the input keeps only failed and unprocessed links. Review custom headers before retrying.
- **Files**　Open the inspector to see speed history, segments and connections. Resume depends on server support for byte ranges and the source remaining the same. Set a global limit from the speed button or a task limit in the new download form.
- **Torrents**　Paste a `magnet:?` link or drop a `.torrent` file onto the main window. Once metadata arrives, select files in the task inspector. Magnet lookup depends on reachable peers. BitTorrent exchanges data with peers and may upload pieces.
- **Expired links**　Use **Refresh link** when offered and supply a fresh URL for the same resource. Separate video and audio sources may need two URLs. Create a new task if the source has changed.
- **Removal**　**Remove from list** keeps the downloaded file. **Delete task & file** also deletes the file. Review the selection in the confirmation dialog.
- **Exit**　Settings control launch at sign-in and the close button. To stop the background service, quit HaDM from the system tray.

<a id="keys"></a>
## Keyboard shortcuts

| Context | Shortcut | Action |
| --- | --- | --- |
| Desktop | Ctrl + N / Ctrl + V | New download / paste a link |
| Desktop | Ctrl + K or Ctrl + F | Focus search |
| Desktop | Ctrl + I / Ctrl + B | Toggle inspector / sidebar |
| Desktop | Ctrl + 1 through 5 | All, active, completed, media, torrents |
| Desktop | Ctrl + , | Open settings |
| Browser | Alt + Shift + D | Open the quality menu |
| Browser | Alt + Shift + P | Toggle capture on the current site |
| Browser | Alt + Shift + M | Open the extension popup |

If a shortcut conflicts with another extension, reassign it in the browser’s extension keyboard settings.

<a id="help"></a>
## Troubleshooting

| Symptom | Next step |
| --- | --- |
| Service offline | Click **Reconnect**. If that fails, quit from the tray, check that `pdm-daemon.exe` and `pdm-transfer.exe` are installed and relaunch. |
| Extension offline or repair required | Open the browser profile where you loaded HaDM. Enable the extension, expand connection help, select **Repair integration**, then **Recheck**. |
| No video qualities | Refresh the tab and start playback. Check the site toggle, media tools and login state. Try pasting the page URL directly. |
| Rate limited or HTTP 429 | Wait before retrying. Reduce default connections and concurrent tasks. |
| Merge or write failure | Check free space, folder permissions, locked files and the status of FFmpeg and FFprobe. |
| Magnet metadata stalls | Check peer counts in the inspector. Try the original torrent file if peers are unavailable. |

<a id="feedback"></a>
## Privacy and feedback

The extension uses site, download and network permissions to detect links, display the player menu and capture downloads. Native Messaging passes requests to the local host. Using current-site cookies for media resolution is off by default. Enabling it can pass login data for the relevant HTTPS site to local media processing. Clipboard detection can be disabled in **Settings → Downloads and paths**.

<img src="assets/report-en.png" width="455" alt="Feedback dialog with optional diagnostics turned off">

The public build prepares reports locally. Open **Feedback** and describe what you did, what happened and what you expected. Contact details are optional. If you include diagnostics, the report adds the service and browser connection states, last operation error code and up to five failed task types, codes and retry flags. Diagnostic fields exclude raw links, paths, cookies and logs. Your own text appears as entered.

Choose **Preview full report**, then copy the report or save JSON to your Windows Downloads folder. Remove personal details before posting to [GitHub Issues](https://github.com/l3onhardt/HaDM/issues/new). Keep your data folder, `runtime.json` and browser profiles private.

<a id="remove"></a>
## Upgrade or uninstall

In versions with online updates, use **Settings → About & updates → Check for updates**. For manual upgrades, pause active downloads, quit from the tray and run the new installer over the existing folder. Reload the extension after its files change. To uninstall, remove HaDM from **Installed apps** in Windows and remove the unpacked extension from each browser profile. Downloads, task history, settings and optional tools under `%LOCALAPPDATA%\PDM` may remain.
