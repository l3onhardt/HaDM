<p align="center"><a href="README.md">简体中文</a>　·　<strong>English</strong></p>

![HaDM · Hakimi Download Manager for Windows x64. Files, media and torrents.](docs/assets/cover-en.png)

<p align="center">
  <a href="https://github.com/l3onhardt/HaDM/releases/download/v1.2.0/HaDM-1.2.0-Setup-x64.exe"><img src="docs/assets/get-en.png" width="286" alt="Download for Windows"></a>
</p>
<p align="center"><a href="https://github.com/l3onhardt/HaDM/releases/download/v1.2.0/HaDM-v1.2.0-win64.zip">Portable ZIP</a>　·　<a href="https://github.com/l3onhardt/HaDM/releases/tag/v1.2.0">Release notes</a>　·　<a href="docs/guide.en.md">User guide</a>　·　<a href="docs/development.en.md">Build from source</a>　·　<a href="https://github.com/l3onhardt/HaDM/issues">Issues</a></p>

**HaDM** puts direct downloads, web video, torrents and magnet links in one Windows queue. Paste a link to start a task, inspect the speed of each segment, then close the main window while the background service keeps downloading.

![HaDM in dark mode with the download queue, speed history and individual connections](docs/assets/desktop-en.png)

<sub>The desktop preview uses sample tasks and simulated transfer rates.</sub>

## Start a download

1. Run [HaDM-1.2.0-Setup-x64.exe](https://github.com/l3onhardt/HaDM/releases/download/v1.2.0/HaDM-1.2.0-Setup-x64.exe) on **Windows 10 or 11 x64**. Setup installs for the current user in `%LOCALAPPDATA%\Programs\HaDM` by default. If WebView2 is missing, setup needs an internet connection.
2. To switch languages, open **设置 → 外观与语言 → 界面语言 → English**. Copy a file or video page URL and press <kbd>Ctrl</kbd> + <kbd>V</kbd> in the main window. You can also drop a `.torrent` file onto the window.
3. Confirm the destination. For media, pick from the quality levels, audio tracks and containers available for the source. Choose **Install missing tools** on the welcome screen if needed.

> [!NOTE]
> The Windows installer for this release is unsigned. Follow the guide to compare your download with the published [SHA-256 checksum](https://github.com/l3onhardt/HaDM/releases/download/v1.2.0/HaDM-1.2.0-Setup-x64.exe.sha256).

Paste several links or a message into the search box to add a batch. If some items fail, review the remaining links and retry.

## Connect a browser

Setup includes the Chromium extension and native messaging host. In **Browser integration**, find Chrome or Edge and choose **Open & copy path**. Turn on **Developer mode**, choose **Load unpacked**, paste the folder path and confirm. Return to HaDM and look for **Connected**.

If an older extension is disabled or marked as unlisted, [check its ID and load the folder again](docs/guide.en.md#browser). You can paste links into HaDM without an extension.

| Goal | Action |
| --- | --- |
| Save audio only or remember a video quality | Open the player’s download menu or press <kbd>Alt</kbd> + <kbd>Shift</kbd> + <kbd>D</kbd> |
| Use the browser for one download | Hold <kbd>Alt</kbd> while clicking the link |
| Pick several files from a page | Right-click, choose **Download links with HaDM** and filter by type or name |
| Leave bandwidth for a video call | Click the speed graph in the title bar and choose a global limit |
| Keep just a few files from a torrent | Open the task inspector and select the files you want |

## Documentation and contributions

| Guide | Topics |
| --- | --- |
| [User guide](docs/guide.en.md) | Verification, browser setup, media tools, keyboard shortcuts, troubleshooting and removal |
| [Privacy and feedback](docs/guide.en.md#feedback) | Browser permissions, local storage, diagnostics and sharing |
| [Developer guide](docs/development.en.md) | Architecture, builds, CLI, tests, packaging and contributions |
| [Feedback inbox](docs/development.en.md#inbox) | Import reports or configure an HTTPS receiver for a custom build |

To report a problem, choose **Feedback** in the sidebar. Describe how to reproduce it, review the report and copy or save it. Remove contact details, private URLs and credentials before opening a [public issue](https://github.com/l3onhardt/HaDM/issues/new).

## License

HaDM source code and documentation are available under the [MIT License](LICENSE). Third-party libraries and separately downloaded media tools retain their own licenses.
